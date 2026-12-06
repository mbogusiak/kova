//! Headless Git worktree lifecycle integration tests (`KOVA-094`) on isolated temporary repos.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration test setup and assertions"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use kova_tools::git::{
    CommitSignature, GitContextOperation, GitError, GitRepository, HeadState, WorktreeAddRequest,
    WorktreeBranchSpec, WorktreeRemoveOptions, WorktreeRole,
};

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

fn init_main_repo(root: &Path) -> GitRepository {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("README.md"), "# kova\n").unwrap();
    git(root, &["add", "README.md"]);
    git(root, &["commit", "-m", "initial commit"]);
    GitRepository::discover(root).unwrap()
}

#[test]
fn lists_main_base_first_with_two_linked_worktrees_from_any_context() {
    let dir = tempfile::tempdir().unwrap();
    let main_root = dir.path().join("repo-main");
    let wt1_path = dir.path().join("wt-task-1");
    let wt2_path = dir.path().join("wt-task-2");

    let main_repo = init_main_repo(&main_root);

    let wt1 = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: wt1_path,
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/task-1".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();
    let wt2 = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: wt2_path,
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/task-2".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();

    assert_eq!(wt1.role, WorktreeRole::Linked);
    assert_eq!(wt1.branch(), Some("feat/task-1"));
    assert_eq!(wt2.role, WorktreeRole::Linked);
    assert_eq!(wt2.branch(), Some("feat/task-2"));

    let from_main = main_repo.list_worktrees().unwrap();
    assert_eq!(from_main.len(), 3);
    assert_eq!(from_main[0].role, WorktreeRole::MainBase);
    assert_eq!(from_main[0].root, main_repo.workdir());
    assert_eq!(
        from_main[0].head,
        Some(HeadState::Branch("main".to_owned()))
    );
    assert!(from_main[0].status.as_ref().unwrap().is_clean);
    assert_eq!(from_main[1].root, wt1.root);
    assert_eq!(from_main[1].branch(), Some("feat/task-1"));
    assert_eq!(from_main[2].root, wt2.root);
    assert_eq!(from_main[2].branch(), Some("feat/task-2"));

    // Calling list_worktrees from inside a linked worktree must still return main BASE at [0].
    let linked_repo = GitRepository::discover(&wt1.root).unwrap();
    let from_linked = linked_repo.list_worktrees().unwrap();
    assert_eq!(from_linked.len(), 3);
    assert_eq!(from_linked[0].role, WorktreeRole::MainBase);
    assert_eq!(from_linked[0].root, main_repo.workdir());
    assert_eq!(from_linked[1].root, wt1.root);
    assert_eq!(from_linked[2].root, wt2.root);
}

#[test]
fn add_worktree_supports_commit_base_existing_branch_detached_and_rejects_invalid_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let main_root = dir.path().join("repo-main");
    let main_repo = init_main_repo(&main_root);

    let first_sha = main_repo.resolve_revision("HEAD").unwrap();
    fs::write(main_root.join("second.txt"), "v2\n").unwrap();
    git(&main_root, &["add", "second.txt"]);
    git(&main_root, &["commit", "-m", "second commit"]);

    // Create from explicit historical commit SHA.
    let from_sha = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-from-sha"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/from-sha".to_owned(),
                base: Some(first_sha.clone()),
            },
        })
        .unwrap();
    assert_eq!(from_sha.head_oid.as_deref(), Some(first_sha.as_str()));
    assert!(!from_sha.root.join("second.txt").exists());

    // Attach an existing local branch that is not checked out elsewhere.
    git(&main_root, &["branch", "feat/existing"]);
    let existing = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-existing"),
            branch_spec: WorktreeBranchSpec::ExistingBranch {
                branch: "feat/existing".to_owned(),
            },
        })
        .unwrap();
    assert_eq!(existing.branch(), Some("feat/existing"));

    // Detached HEAD worktree.
    let detached = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-detached"),
            branch_spec: WorktreeBranchSpec::Detached {
                base: Some(first_sha),
            },
        })
        .unwrap();
    assert!(matches!(detached.head, Some(HeadState::Detached(_))));

    // Boundary errors: invalid branch name.
    assert!(matches!(
        main_repo.add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-bad-branch"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "--invalid".to_owned(),
                base: None,
            },
        }),
        Err(GitError::InvalidBranchName(_))
    ));

    // Non-existent base revision.
    assert!(matches!(
        main_repo.add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-bad-base"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/bad-base".to_owned(),
                base: Some("deadbeefdeadbeef".to_owned()),
            },
        }),
        Err(GitError::CommitNotFound(_))
    ));

    // Existing target path must be rejected without touching its contents.
    let occupied = dir.path().join("occupied");
    fs::create_dir_all(&occupied).unwrap();
    fs::write(occupied.join("keep.txt"), "do not delete\n").unwrap();
    assert!(matches!(
        main_repo.add_worktree(&WorktreeAddRequest {
            target_path: occupied.clone(),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/occupied".to_owned(),
                base: None,
            },
        }),
        Err(GitError::WorktreePathAlreadyExists(_))
    ));
    assert_eq!(
        fs::read_to_string(occupied.join("keep.txt")).unwrap(),
        "do not delete\n"
    );

    // Branch already checked out in another worktree.
    assert!(matches!(
        main_repo.add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-dup-branch"),
            branch_spec: WorktreeBranchSpec::ExistingBranch {
                branch: "feat/existing".to_owned(),
            },
        }),
        Err(GitError::BranchAlreadyCheckedOut { ref branch, .. }) if branch == "feat/existing"
    ));

    // Unborn repository cannot add worktrees.
    let unborn_root = dir.path().join("unborn");
    let unborn_repo = GitRepository::init(&unborn_root).unwrap();
    assert!(matches!(
        unborn_repo.add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-unborn"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/unborn".to_owned(),
                base: None,
            },
        }),
        Err(GitError::UnbornHead)
    ));
}

#[test]
fn remove_worktree_protects_main_base_and_dirty_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    let main_root = dir.path().join("repo-main");
    let main_repo = init_main_repo(&main_root);

    let wt_clean = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-clean"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/clean".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();
    let wt_dirty = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-dirty"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/dirty".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();

    // main BASE is never removable, even with confirm_dirty = true.
    assert!(matches!(
        main_repo.remove_worktree(
            main_repo.workdir(),
            WorktreeRemoveOptions {
                confirm_dirty: false,
            }
        ),
        Err(GitError::CannotRemoveMainWorktree(_))
    ));
    assert!(matches!(
        main_repo.remove_worktree(
            main_repo.workdir(),
            WorktreeRemoveOptions {
                confirm_dirty: true,
            }
        ),
        Err(GitError::CannotRemoveMainWorktree(_))
    ));
    assert!(main_repo.workdir().join("README.md").is_file());

    // Clean worktree removes cleanly without confirmation.
    let removed_clean = main_repo
        .remove_worktree(
            &wt_clean.root,
            WorktreeRemoveOptions {
                confirm_dirty: false,
            },
        )
        .unwrap();
    assert_eq!(removed_clean.removed_root, wt_clean.root);
    assert_eq!(removed_clean.branch.as_deref(), Some("feat/clean"));
    assert!(!removed_clean.forced);
    assert!(!wt_clean.root.exists());

    // Dirty worktree (modified + staged + untracked) is blocked when confirm_dirty = false.
    fs::write(wt_dirty.root.join("README.md"), "modified\n").unwrap();
    fs::write(wt_dirty.root.join("staged.txt"), "staged\n").unwrap();
    git(&wt_dirty.root, &["add", "staged.txt"]);
    fs::write(wt_dirty.root.join("untracked.txt"), "untracked\n").unwrap();

    let blocked = main_repo.remove_worktree(
        &wt_dirty.root,
        WorktreeRemoveOptions {
            confirm_dirty: false,
        },
    );
    assert!(matches!(
        blocked,
        Err(GitError::DirtyWorktree { ref files, .. })
            if files.iter().any(|f| f == "README.md")
                && files.iter().any(|f| f == "staged.txt")
                && files.iter().any(|f| f == "untracked.txt")
    ));
    assert_eq!(
        fs::read_to_string(wt_dirty.root.join("README.md")).unwrap(),
        "modified\n"
    );
    assert!(wt_dirty.root.join("untracked.txt").is_file());

    // Explicit confirmation removes the dirty worktree cleanly.
    let removed_dirty = main_repo
        .remove_worktree(
            &wt_dirty.root,
            WorktreeRemoveOptions {
                confirm_dirty: true,
            },
        )
        .unwrap();
    assert!(removed_dirty.forced);
    assert!(!wt_dirty.root.exists());
}

#[test]
fn remove_worktree_refuses_locked_and_unknown_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    let main_root = dir.path().join("repo-main");
    let main_repo = init_main_repo(&main_root);

    let wt_locked = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-locked"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/locked".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();

    git(
        &main_root,
        &[
            "worktree",
            "lock",
            "--reason",
            "active build",
            wt_locked.root.to_str().unwrap(),
        ],
    );
    let locked_err = main_repo.remove_worktree(
        &wt_locked.root,
        WorktreeRemoveOptions {
            confirm_dirty: true,
        },
    );
    assert!(matches!(
        locked_err,
        Err(GitError::WorktreeLocked { ref reason, .. })
            if reason.as_deref() == Some("active build")
    ));
    assert!(wt_locked.root.join("README.md").is_file());

    assert!(matches!(
        main_repo.remove_worktree(
            dir.path().join("does-not-exist"),
            WorktreeRemoveOptions::default()
        ),
        Err(GitError::WorktreeNotFound(_))
    ));
}

#[test]
fn existing_stage_commit_branch_and_merge_operations_work_in_linked_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let main_root = dir.path().join("repo-main");
    let main_repo = init_main_repo(&main_root);

    let wt = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-feature"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/worktree-ops".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();

    // Stage and commit inside the linked worktree using KOVA-043 APIs.
    let wt_repo = GitRepository::discover(&wt.root).unwrap();
    fs::write(wt.root.join("feature.txt"), "hello from worktree\n").unwrap();
    wt_repo.stage("feature.txt").unwrap();
    let signature = CommitSignature {
        name: "Tester".to_owned(),
        email: "tester@example.com".to_owned(),
    };
    let summary = wt_repo
        .commit("add feature in linked worktree", Some(&signature))
        .unwrap();
    assert_ne!(summary.short_id(), "");
    assert_eq!(wt_repo.status().unwrap(), Vec::new());

    // Main BASE remained untouched and clean.
    assert!(!main_repo.workdir().join("feature.txt").exists());
    assert_eq!(main_repo.status().unwrap(), Vec::new());

    // Branch listing and KOVA-080 merge on main BASE integrate the linked worktree branch.
    let branches = main_repo.branches().unwrap();
    assert!(branches.local.iter().any(|b| b.name == "feat/worktree-ops"));
    main_repo
        .run_context_operation(&GitContextOperation::Merge("feat/worktree-ops".to_owned()))
        .unwrap();
    assert_eq!(
        fs::read_to_string(main_repo.workdir().join("feature.txt")).unwrap(),
        "hello from worktree\n"
    );
}
