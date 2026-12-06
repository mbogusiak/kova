//! End-to-end headless worktree lifecycle tests across `kova_tools`, `kova_core`, and `kova_app`.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration test setup and assertions"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use kova_app::worktree::{
    WorktreeLifecycleError, create_task_worktree, list_managed_worktrees, remove_task_worktree,
    sync_worktrees_into_contexts,
};
use kova_config::KovaPaths;
use kova_core::{ProjectId, WorkspaceContexts, WorktreeId, load_workspace_contexts};
use kova_tools::git::{
    GitError, GitRepository, WorktreeAddRequest, WorktreeBranchSpec, WorktreeRemoveOptions,
    WorktreeRole,
};
use tempfile::TempDir;

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .expect("git available");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn setup_project(temp: &TempDir) -> (KovaPaths, GitRepository, WorkspaceContexts, ProjectId) {
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("isolated temp paths are absolute");

    let main_root = temp.path().join("project-main");
    fs::create_dir_all(&main_root).unwrap();
    git(&main_root, &["init", "-b", "main"]);
    fs::write(main_root.join("README.md"), "base\n").unwrap();
    git(&main_root, &["add", "README.md"]);
    git(&main_root, &["commit", "-m", "initial"]);

    let repo = GitRepository::discover(&main_root).unwrap();
    let mut contexts = WorkspaceContexts::default();
    let project_id = contexts.open_project(&main_root, &paths).unwrap();
    (paths, repo, contexts, project_id)
}

#[test]
fn creates_lists_and_safely_removes_task_worktrees_with_main_base_fallback() {
    let temp = TempDir::new().unwrap();
    let (paths, repo, mut contexts, project_id) = setup_project(&temp);
    let main_id = contexts.projects[&project_id].main_worktree_id().unwrap();

    let task1 = create_task_worktree(
        &repo,
        &mut contexts,
        &project_id,
        &WorktreeAddRequest {
            target_path: temp.path().join("wt-task-1"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/task-1".to_owned(),
                base: Some("main".to_owned()),
            },
        },
        &paths,
    )
    .unwrap();
    let task2 = create_task_worktree(
        &repo,
        &mut contexts,
        &project_id,
        &WorktreeAddRequest {
            target_path: temp.path().join("wt-task-2"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/task-2".to_owned(),
                base: Some("main".to_owned()),
            },
        },
        &paths,
    )
    .unwrap();

    let task1_id = task1.worktree_id.clone().expect("stable WorktreeId");
    let task2_id = task2.worktree_id.clone().expect("stable WorktreeId");
    assert_eq!(
        task1_id,
        WorktreeId::from_root(&task1.entry.root, &paths).unwrap()
    );
    assert_eq!(
        task2_id,
        WorktreeId::from_root(&task2.entry.root, &paths).unwrap()
    );
    assert_ne!(task1_id, main_id);
    assert_ne!(task1_id, task2_id);

    contexts.activate(&paths, &project_id, &task1_id).unwrap();
    let listed = list_managed_worktrees(&repo, &contexts, &project_id, &paths).unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0].entry.role, WorktreeRole::MainBase);
    assert_eq!(listed[0].worktree_id, Some(main_id.clone()));
    assert!(listed[0].is_registered && !listed[0].is_active);
    let listed_task1 = listed
        .iter()
        .find(|w| w.worktree_id.as_ref() == Some(&task1_id))
        .expect("task1 present");
    assert_eq!(listed_task1.entry.branch(), Some("feat/task-1"));
    assert!(listed_task1.is_registered && listed_task1.is_active);

    // Dirty task1 is blocked without explicit confirmation; state & files stay intact.
    fs::write(task1.entry.root.join("README.md"), "dirty edit\n").unwrap();
    fs::write(task1.entry.root.join("scratch.txt"), "untracked\n").unwrap();
    let blocked = remove_task_worktree(
        &repo,
        &mut contexts,
        &project_id,
        &task1_id,
        WorktreeRemoveOptions {
            confirm_dirty: false,
        },
        &paths,
    );
    assert!(matches!(
        blocked,
        Err(WorktreeLifecycleError::Git(GitError::DirtyWorktree { .. }))
    ));
    assert!(task1.entry.root.join("scratch.txt").is_file());
    assert_eq!(
        contexts.active.as_ref().map(|a| &a.worktree_id),
        Some(&task1_id)
    );

    // Confirming dirty removal deletes task1, unregisters it, and returns active to main BASE.
    let outcome = remove_task_worktree(
        &repo,
        &mut contexts,
        &project_id,
        &task1_id,
        WorktreeRemoveOptions {
            confirm_dirty: true,
        },
        &paths,
    )
    .unwrap();
    assert!(outcome.forced);
    assert_eq!(outcome.branch.as_deref(), Some("feat/task-1"));
    assert!(!task1.entry.root.exists());
    assert_eq!(
        contexts.active.as_ref().map(|a| &a.worktree_id),
        Some(&main_id)
    );
    contexts.validate(&paths).unwrap();
    contexts.save(&paths).unwrap();
    assert_eq!(load_workspace_contexts(&paths).unwrap(), Some(contexts));
}

#[test]
fn protects_main_base_and_syncs_externally_created_worktrees() {
    let temp = TempDir::new().unwrap();
    let (paths, repo, mut contexts, project_id) = setup_project(&temp);
    let main_id = contexts.projects[&project_id].main_worktree_id().unwrap();

    let main_err = remove_task_worktree(
        &repo,
        &mut contexts,
        &project_id,
        &main_id,
        WorktreeRemoveOptions {
            confirm_dirty: true,
        },
        &paths,
    );
    assert!(matches!(
        main_err,
        Err(WorktreeLifecycleError::Git(
            GitError::CannotRemoveMainWorktree(_)
        ))
    ));
    assert!(repo.workdir().join("README.md").is_file());

    let external_path = temp.path().join("wt-external");
    git(
        repo.workdir(),
        &[
            "worktree",
            "add",
            "-b",
            "feat/external",
            external_path.to_str().unwrap(),
            "main",
        ],
    );
    let synced = sync_worktrees_into_contexts(&repo, &mut contexts, &project_id, &paths).unwrap();
    assert_eq!(synced.len(), 2);
    assert_eq!(synced[0].entry.role, WorktreeRole::MainBase);
    assert!(
        synced
            .iter()
            .all(|w| w.is_registered && w.worktree_id.is_some())
    );
    assert_eq!(synced[1].entry.branch(), Some("feat/external"));
}
