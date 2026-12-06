//! Headless integration tests for `kova_app::worktree_ui` Mini-Herdr host routing (`KOVA-103`):
//! - `File:line` opens the matching physical worktree (never `main BASE` when targeting a task worktree)
//! - Explicit human `Y/N` on a blocked session updates the global `Blocked` queue
//! - Session launch menu (`Claude`/`Codex`/`Gemini`/`Shell`) scopes requests to the active worktree

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests abort with clear failure context"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use kova_app::worktree_ui::{
    MiniHerdrDispatchOutcome, WorktreeUiCoordinator, WorktreeUiDispatchOutcome, WorktreeUiError,
};
use kova_config::KovaPaths;
use kova_core::{ProjectId, WorkspaceContexts, WorktreeId};
use kova_tools::herdr::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, CoreIdentity, QualifiedTerminalRef,
    SessionAvailability, SessionBinding, SessionId, SessionKind, SessionLifecycle, SessionSnapshot,
};
use kova_ui::{
    BlockedDecision, FileLinkError, MiniHerdrHostCommand, MiniHerdrLaunchItem, WorktreeHostCommand,
};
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
    fs::create_dir_all(dir.join("src")).unwrap();
    git(dir, &["init", "-b", "main"]);
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    git(dir, &["add", "src/main.rs"]);
    git(dir, &["commit", "-m", "initial"]);
}

fn blocked_session(
    project_id: ProjectId,
    worktree_id: WorktreeId,
    worktree_root: &Path,
    session_id: &str,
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
            name: Some("Claude".to_owned()),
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
        lifecycle: SessionLifecycle::Blocked {
            kind: Some(BlockedKind::Permission),
            summary: Some("Run git status?".to_owned()),
        },
        availability: SessionAvailability::Live,
        output_len: 0,
        pending_draft: None,
    }
}

#[test]
fn file_line_routes_to_matching_physical_task_worktree_and_rejects_main_base_escape() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);

    let paths = KovaPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
    )
    .unwrap();
    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);
    let project_id = coord.open_project(&repo_dir).unwrap();

    // Create a linked task worktree.
    let created = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: project_id.clone(),
            branch: "feat/KOVA-103-routing".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::WorktreeCreated { active, .. } = created else {
        panic!("expected WorktreeCreated");
    };
    let task_wt_id = active.worktree_id.clone();
    let task_root = active.worktree_root.clone();
    assert_ne!(
        fs::canonicalize(&task_root).unwrap(),
        fs::canonicalize(&repo_dir).unwrap()
    );

    // Click `src/main.rs:1:4` inside Mini-Herdr of the task worktree -> resolves to task_root!
    let outcome = coord
        .handle_mini_herdr_command(MiniHerdrHostCommand::OpenFileLink {
            project_id: project_id.clone(),
            worktree_id: task_wt_id.clone(),
            path: "src/main.rs".to_owned(),
            line: 1,
            column: Some(4),
        })
        .unwrap();
    let MiniHerdrDispatchOutcome::OpenFileInWorktree {
        absolute_path,
        line,
        column,
        worktree_id,
        ..
    } = outcome
    else {
        panic!("expected OpenFileInWorktree");
    };
    assert_eq!(worktree_id, task_wt_id);
    assert_eq!(
        absolute_path,
        fs::canonicalize(task_root.join("src/main.rs")).unwrap()
    );
    assert_eq!(line, 1);
    assert_eq!(column, 4);

    // Attempting to open a file physically located in main BASE while scoped to task_wt fails.
    let main_file = fs::canonicalize(repo_dir.join("src/main.rs"))
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let escaped = coord.handle_mini_herdr_command(MiniHerdrHostCommand::OpenFileLink {
        project_id,
        worktree_id: task_wt_id,
        path: main_file,
        line: 1,
        column: None,
    });
    assert!(matches!(
        escaped,
        Err(WorktreeUiError::FileLink(
            FileLinkError::OutsideWorktreeRoot { .. }
        ))
    ));
}

#[test]
fn blocked_yn_updates_global_blocked_queue_and_launch_menu_activates_worktree() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);

    let paths = KovaPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
    )
    .unwrap();
    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);
    let project_id = coord.open_project(&repo_dir).unwrap();
    let main_wt_id = coord
        .contexts()
        .projects
        .get(&project_id)
        .unwrap()
        .main_worktree_id()
        .unwrap();

    coord.update_sessions(
        project_id.clone(),
        main_wt_id.clone(),
        vec![blocked_session(
            project_id.clone(),
            main_wt_id.clone(),
            &repo_dir,
            "s-1",
        )],
    );
    assert_eq!(coord.build_blocked_queue_snapshot().items.len(), 1);

    // Explicit human Approve (`Y`) resolves the blocked prompt and clears the global queue.
    let outcome = coord
        .handle_mini_herdr_command(MiniHerdrHostCommand::RespondBlocked {
            project_id: project_id.clone(),
            worktree_id: main_wt_id.clone(),
            session_id: SessionId::new("s-1"),
            decision: BlockedDecision::Approve,
        })
        .unwrap();
    let MiniHerdrDispatchOutcome::BlockedResolved {
        decision,
        next_lifecycle,
        blocked_snapshot,
        ..
    } = outcome
    else {
        panic!("expected BlockedResolved");
    };
    assert_eq!(decision, BlockedDecision::Approve);
    assert_eq!(next_lifecycle, SessionLifecycle::Working);
    assert_eq!(blocked_snapshot.items, []);
    assert_eq!(coord.build_blocked_queue_snapshot().items, []);

    // Launch menu supports Claude/Codex/Gemini/Shell scoped to active worktree.
    for item in MiniHerdrLaunchItem::ALL {
        let launched = coord
            .handle_mini_herdr_command(MiniHerdrHostCommand::LaunchSession {
                project_id: project_id.clone(),
                worktree_id: main_wt_id.clone(),
                item,
            })
            .unwrap();
        assert!(matches!(
            launched,
            MiniHerdrDispatchOutcome::SessionLaunchRequested { item: got, .. } if got == item
        ));
    }
}
