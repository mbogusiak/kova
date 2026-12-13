//! Headless integration tests for `kova_app::worktree_ui` routing:
//! cross-project `Blocked` queue activation, `+ Task` creation, and `Finish` boundary policies
//! (`KOVA-093`, `KOVA-094`, `KOVA-097`, `KOVA-102`).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests abort with clear failure context"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use kova_app::worktree_ui::{WorktreeUiCoordinator, WorktreeUiDispatchOutcome, WorktreeUiError};
use kova_config::KovaPaths;
use kova_core::{ProjectId, WorkspaceContexts, WorktreeId};
use kova_tools::herdr::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, CoreIdentity, QualifiedTerminalRef,
    SessionAvailability, SessionBinding, SessionId, SessionKind, SessionLifecycle, SessionSnapshot,
};
use kova_ui::{FinishActionKind, WorktreeHostCommand};
use tempfile::TempDir;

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
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    fs::write(dir.join("README.md"), "# repo\n").unwrap();
    git(dir, &["add", "README.md"]);
    git(dir, &["commit", "-m", "initial"]);
}

fn make_blocked_session(
    project_id: ProjectId,
    worktree_id: WorktreeId,
    worktree_root: &Path,
    session_id: &str,
    summary: &str,
) -> SessionSnapshot {
    SessionSnapshot {
        binding: SessionBinding {
            session_id: SessionId::new(session_id),
            project_id,
            worktree_id,
            worktree_root: worktree_root.to_path_buf(),
            expected_cwd: worktree_root.to_path_buf(),
            kind: SessionKind::Agent(AgentProviderSpec {
                provider: AgentProviderKind::Claude,
                template: Some("claude".to_owned()),
                argv: vec!["claude".to_owned()],
                initial_task: None,
                verified_template: true,
            }),
            terminal: QualifiedTerminalRef {
                core: CoreIdentity {
                    machine: None,
                    core_id: "core-test".to_owned(),
                    generation: 1,
                },
                address: format!("t-{session_id}"),
            },
            name: Some("claude".to_owned()),
            spawn_pending: false,
            first_message_unconfirmed: false,
        },
        lifecycle: SessionLifecycle::Blocked {
            kind: Some(BlockedKind::Permission),
            summary: Some(summary.to_owned()),
        },
        availability: SessionAvailability::Live,
        output_len: 0,
        pending_draft: None,
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "end-to-end two-project blocked-queue routing test"
)]
fn cross_project_blocked_queue_activates_exact_project_worktree_and_session() {
    let temp = TempDir::new().unwrap();
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .unwrap();
    let repo_a = temp.path().join("alpha");
    let repo_b = temp.path().join("beta");
    init_repo(&repo_a);
    init_repo(&repo_b);

    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);
    let proj_a = coord.open_project(&repo_a).unwrap();
    let proj_b = coord.open_project(&repo_b).unwrap();

    // Both projects create a linked worktree with the exact same branch name.
    let created_a = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: proj_a.clone(),
            branch: "feat/shared-task".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: std::collections::BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::WorktreeCreated {
        active: active_a,
        bar_snapshot: snap_a,
    } = created_a
    else {
        panic!("expected WorktreeCreated for alpha");
    };
    assert!(snap_a.items[0].is_main_base);
    assert_eq!(snap_a.items.len(), 2);

    let created_b = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: proj_b.clone(),
            branch: "feat/shared-task".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: std::collections::BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::WorktreeCreated {
        active: active_b, ..
    } = created_b
    else {
        panic!("expected WorktreeCreated for beta");
    };

    // Active context is currently beta's worktree.
    assert_eq!(coord.contexts().active.as_ref(), Some(&active_b));

    // Register blocked sessions in both projects.
    coord.update_sessions(
        proj_a.clone(),
        active_a.worktree_id.clone(),
        vec![make_blocked_session(
            proj_a.clone(),
            active_a.worktree_id.clone(),
            &active_a.worktree_root,
            "sess-alpha",
            "Approve bash command with token=secret_alpha",
        )],
    );
    coord.update_sessions(
        proj_b.clone(),
        active_b.worktree_id.clone(),
        vec![make_blocked_session(
            proj_b.clone(),
            active_b.worktree_id.clone(),
            &active_b.worktree_root,
            "sess-beta",
            "Approve edit",
        )],
    );

    let queue = coord.build_blocked_queue_snapshot();
    assert_eq!(queue.items.len(), 2);
    let alpha_item = queue
        .items
        .iter()
        .find(|item| item.session_id == "sess-alpha")
        .unwrap();
    assert_eq!(alpha_item.project_id, proj_a);
    assert_eq!(alpha_item.worktree_id, active_a.worktree_id);
    assert!(!alpha_item.summary.contains("secret_alpha"));

    // Activate alpha's blocked session while currently in beta.
    let outcome = coord
        .handle_command(WorktreeHostCommand::ActivateBlockedTarget {
            project_id: alpha_item.project_id.clone(),
            worktree_id: alpha_item.worktree_id.clone(),
            session_id: alpha_item.session_id.clone(),
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::BlockedTargetActivated {
        active,
        session_id,
        bar_snapshot,
    } = outcome
    else {
        panic!("expected BlockedTargetActivated");
    };
    assert_eq!(active.project_id, proj_a);
    assert_eq!(active.worktree_id, active_a.worktree_id);
    assert_eq!(session_id, "sess-alpha");
    assert_eq!(bar_snapshot.project_id, proj_a);
    assert_eq!(coord.contexts().active.as_ref(), Some(&active_a));
}

#[test]
fn finish_cleanup_enforces_dirty_confirmation_and_returns_to_main_base() {
    let temp = TempDir::new().unwrap();
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .unwrap();
    let repo_dir = temp.path().join("service");
    init_repo(&repo_dir);

    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);
    let proj_id = coord.open_project(&repo_dir).unwrap();
    let main_wt_id = coord
        .contexts()
        .projects
        .get(&proj_id)
        .unwrap()
        .main_worktree_id()
        .unwrap();

    // main BASE is always protected from Finish actions.
    let main_err = coord
        .handle_command(WorktreeHostCommand::ExecuteFinish {
            project_id: proj_id.clone(),
            worktree_id: main_wt_id.clone(),
            kind: FinishActionKind::CleanupWorktree,
            confirm_dirty: true,
        })
        .unwrap_err();
    assert!(matches!(
        main_err,
        WorktreeUiError::MainBaseProtected { .. }
    ));

    // Create a linked task worktree and make it dirty.
    let created = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: proj_id.clone(),
            branch: "feat/cleanup-test".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: std::collections::BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::WorktreeCreated { active, .. } = created else {
        panic!("expected WorktreeCreated");
    };
    fs::write(active.worktree_root.join("dirty.txt"), "uncommitted\n").unwrap();

    // Without confirm_dirty, KOVA-093/KOVA-094 boundary must reject cleanup.
    let err = coord
        .handle_command(WorktreeHostCommand::ExecuteFinish {
            project_id: proj_id.clone(),
            worktree_id: active.worktree_id.clone(),
            kind: FinishActionKind::CleanupWorktree,
            confirm_dirty: false,
        })
        .unwrap_err();
    assert!(matches!(
        err,
        WorktreeUiError::DirtyConfirmationRequired { .. }
    ));
    assert!(active.worktree_root.exists());

    // With explicit confirm_dirty: true, cleanup removes worktree and falls back to main BASE.
    let completed = coord
        .handle_command(WorktreeHostCommand::ExecuteFinish {
            project_id: proj_id.clone(),
            worktree_id: active.worktree_id.clone(),
            kind: FinishActionKind::CleanupWorktree,
            confirm_dirty: true,
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::FinishCompleted {
        result,
        active: post_active,
        bar_snapshot,
    } = completed
    else {
        panic!("expected FinishCompleted");
    };
    assert!(result.succeeded);
    assert!(!active.worktree_root.exists());
    assert_eq!(
        post_active.as_ref().map(|a| &a.worktree_id),
        Some(&main_wt_id),
        "active context must atomically return to main BASE"
    );
    assert_eq!(bar_snapshot.items.len(), 1);
    assert!(bar_snapshot.items[0].is_main_base);
    assert_eq!(bar_snapshot.active_worktree_id, main_wt_id);
}

#[test]
fn finish_local_merge_merges_clean_task_branch_into_main_base() {
    let temp = TempDir::new().unwrap();
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .unwrap();
    let repo_dir = temp.path().join("merge-repo");
    init_repo(&repo_dir);

    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);
    let proj_id = coord.open_project(&repo_dir).unwrap();

    let created = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: proj_id.clone(),
            branch: "feat/merge-me".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: std::collections::BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::WorktreeCreated { active, .. } = created else {
        panic!("expected WorktreeCreated");
    };

    // Commit a new file on the linked worktree branch.
    fs::write(active.worktree_root.join("feature.txt"), "hello\n").unwrap();
    git(&active.worktree_root, &["add", "feature.txt"]);
    git(&active.worktree_root, &["commit", "-m", "add feature"]);

    let outcome = coord
        .handle_command(WorktreeHostCommand::ExecuteFinish {
            project_id: proj_id,
            worktree_id: active.worktree_id,
            kind: FinishActionKind::LocalMerge,
            confirm_dirty: false,
        })
        .unwrap();
    assert!(matches!(
        outcome,
        WorktreeUiDispatchOutcome::FinishCompleted { .. }
    ));
    assert!(
        repo_dir.join("feature.txt").exists(),
        "local merge must bring feature.txt into main BASE"
    );
}

#[test]
fn select_worktree_uses_cached_bar_snapshot_and_switches_active_id_immediately() {
    let temp = TempDir::new().unwrap();
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .unwrap();
    let repo_dir = temp.path().join("instant-switch");
    init_repo(&repo_dir);

    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);
    let proj_id = coord.open_project(&repo_dir).unwrap();
    let main_wt_id = coord
        .contexts()
        .projects
        .get(&proj_id)
        .unwrap()
        .main_worktree_id()
        .unwrap();

    let created = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: proj_id.clone(),
            branch: "feat/instant".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: std::collections::BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::WorktreeCreated {
        active: linked_active,
        bar_snapshot: created_snapshot,
    } = created
    else {
        panic!("expected WorktreeCreated");
    };
    let linked_wt_id = linked_active.worktree_id.clone();
    assert_eq!(created_snapshot.active_worktree_id, linked_wt_id);
    assert!(coord.cached_bar_snapshot(&proj_id).is_some());

    // Dirty the linked worktree on disk AFTER the snapshot was cached.
    fs::write(linked_active.worktree_root.join("untracked.txt"), "dirty\n").unwrap();

    // Switching to main BASE must serve from cache immediately without running `git status`,
    // updating `active_worktree_id` while keeping the cached dirty count (0) until background refresh.
    let to_main = coord
        .handle_command(WorktreeHostCommand::SelectWorktree {
            project_id: proj_id.clone(),
            worktree_id: main_wt_id.clone(),
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::Activated {
        active: main_active,
        bar_snapshot: main_snapshot,
    } = to_main
    else {
        panic!("expected Activated");
    };
    assert_eq!(main_active.worktree_id, main_wt_id);
    assert_eq!(main_snapshot.active_worktree_id, main_wt_id);
    let linked_item_cached = main_snapshot
        .items
        .iter()
        .find(|item| item.worktree_id == linked_wt_id)
        .unwrap();
    assert_eq!(
        linked_item_cached.changed_count, 0,
        "hot-path SelectWorktree must reuse cached snapshot without synchronous git status"
    );

    // Second switch back to the linked worktree also uses cache and flips active_worktree_id.
    let to_linked = coord
        .handle_command(WorktreeHostCommand::SelectWorktree {
            project_id: proj_id.clone(),
            worktree_id: linked_wt_id.clone(),
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::Activated {
        active: back_active,
        bar_snapshot: back_snapshot,
    } = to_linked
    else {
        panic!("expected Activated");
    };
    assert_eq!(back_active.worktree_id, linked_wt_id);
    assert_eq!(back_snapshot.active_worktree_id, linked_wt_id);

    // Background refresh updates changed_count while preserving the current active_worktree_id.
    let repo = kova_tools::git::GitRepository::discover(&repo_dir).unwrap();
    let fresh_entries = repo.list_worktrees().unwrap();
    let refreshed = coord
        .apply_refreshed_worktree_entries(&proj_id, fresh_entries)
        .unwrap();
    assert_eq!(refreshed.active_worktree_id, linked_wt_id);
    let linked_item_refreshed = refreshed
        .items
        .iter()
        .find(|item| item.worktree_id == linked_wt_id)
        .unwrap();
    assert_eq!(linked_item_refreshed.changed_count, 1);
    assert!(linked_item_refreshed.is_dirty);
}
