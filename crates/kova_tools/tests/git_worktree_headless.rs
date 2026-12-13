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

#[test]
fn open_worktree_binds_exact_checkout_root() {
    let dir = tempfile::tempdir().unwrap();
    let main_root = dir.path().join("repo-main");
    let main_repo = init_main_repo(&main_root);

    let wt_a = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-a"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/a".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();
    let wt_b = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-b"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/b".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();
    let other_root = dir.path().join("other-repo");
    let other_repo = init_main_repo(&other_root);

    let opened_main = GitRepository::open_worktree(&main_root).unwrap();
    let opened_a = GitRepository::open_worktree(&wt_a.root).unwrap();
    let opened_b = GitRepository::open_worktree(&wt_b.root).unwrap();
    let opened_other = GitRepository::open_worktree(&other_root).unwrap();

    assert_eq!(opened_main.workdir(), main_repo.workdir());
    assert_eq!(opened_a.workdir(), wt_a.root);
    assert_eq!(opened_b.workdir(), wt_b.root);
    assert_eq!(opened_other.workdir(), other_repo.workdir());
    assert_eq!(opened_a.head().unwrap().label(), "feat/a");
    assert_eq!(opened_b.head().unwrap().label(), "feat/b");

    // A nested subdirectory inside a checkout must NOT accidentally bind to its parent repo.
    let nested = wt_a.root.join("subdir");
    fs::create_dir_all(&nested).unwrap();
    assert!(matches!(
        GitRepository::open_worktree(&nested),
        Err(GitError::NotARepository(_))
    ));
}

#[test]
fn stage_unstage_commit_isolated_between_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    let main_root = dir.path().join("repo-main");
    let main_repo = init_main_repo(&main_root);

    let wt_a = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-a"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/iso-a".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();
    let wt_b = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: dir.path().join("wt-b"),
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/iso-b".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();

    let repo_a = GitRepository::open_worktree(&wt_a.root).unwrap();
    let repo_b = GitRepository::open_worktree(&wt_b.root).unwrap();

    fs::write(wt_a.root.join("only_a.txt"), "alpha\n").unwrap();
    fs::write(wt_b.root.join("only_b.txt"), "beta\n").unwrap();

    // Staging in A does not leak into B's index or status.
    repo_a.stage("only_a.txt").unwrap();
    assert!(
        repo_a
            .status()
            .unwrap()
            .iter()
            .any(|s| s.path == "only_a.txt" && s.staged.is_some())
    );
    let status_b = repo_b.status().unwrap();
    assert!(status_b.iter().all(|s| s.staged.is_none()));
    assert!(status_b.iter().any(|s| s.path == "only_b.txt"));
    assert!(!status_b.iter().any(|s| s.path == "only_a.txt"));

    // Cross-worktree absolute path is rejected as OutsideWorkingTree.
    assert!(matches!(
        repo_a.relative_path(wt_b.root.join("only_b.txt")),
        Err(GitError::OutsideWorkingTree(_))
    ));

    // Unstage + restage + commit in A leaves B untouched.
    repo_a.unstage("only_a.txt").unwrap();
    assert!(repo_a.status().unwrap().iter().all(|s| s.staged.is_none()));
    repo_a.stage("only_a.txt").unwrap();
    let sig = CommitSignature {
        name: "Tester".to_owned(),
        email: "tester@example.com".to_owned(),
    };
    repo_a.commit("add only_a", Some(&sig)).unwrap();
    assert_eq!(repo_a.status().unwrap(), Vec::new());
    assert_eq!(repo_b.status().unwrap().len(), 1);
}

#[test]
fn commit_and_push_pushes_to_bare_remote_and_reports_push_failure_without_losing_commit() {
    let dir = tempfile::tempdir().unwrap();
    let bare_root = dir.path().join("remote.git");
    fs::create_dir_all(&bare_root).unwrap();
    git(&bare_root, &["init", "--bare"]);

    let main_root = dir.path().join("repo-main");
    let main_repo = init_main_repo(&main_root);
    git(
        &main_root,
        &["remote", "add", "origin", bare_root.to_str().unwrap()],
    );
    git(&main_root, &["push", "-u", "origin", "main"]);

    let sig = CommitSignature {
        name: "Tester".to_owned(),
        email: "tester@example.com".to_owned(),
    };

    // Case 1: valid upstream -> commit succeeds and push succeeds.
    fs::write(main_root.join("pushed.txt"), "hello\n").unwrap();
    main_repo.stage("pushed.txt").unwrap();
    let ok_outcome = main_repo
        .commit_and_push("feat: push test", Some(&sig))
        .unwrap();
    assert_eq!(ok_outcome.commit.summary, "feat: push test");
    assert!(
        ok_outcome.push_result.is_ok(),
        "expected push to succeed: {:?}",
        ok_outcome.push_result
    );
    let remote_head = git(&bare_root, &["rev-parse", "refs/heads/main"]);
    assert_eq!(remote_head, ok_outcome.commit.id);

    // Case 2: local repo without any remote -> commit is preserved, push reports Err.
    let no_remote_root = dir.path().join("repo-no-remote");
    let no_remote_repo = init_main_repo(&no_remote_root);
    fs::write(no_remote_root.join("local.txt"), "offline\n").unwrap();
    no_remote_repo.stage("local.txt").unwrap();
    let failed_push = no_remote_repo
        .commit_and_push("feat: local only", Some(&sig))
        .unwrap();
    assert_eq!(failed_push.commit.summary, "feat: local only");
    assert!(failed_push.push_result.is_err());
    // Commit was NOT rolled back.
    assert_eq!(
        no_remote_repo.resolve_revision("HEAD").unwrap(),
        failed_push.commit.id
    );
    assert_eq!(no_remote_repo.status().unwrap(), Vec::new());
}

#[test]
fn staged_diff_summary_respects_size_limit_and_lists_staged_paths() {
    let dir = tempfile::tempdir().unwrap();
    let main_root = dir.path().join("repo-main");
    let repo = init_main_repo(&main_root);

    assert_eq!(repo.staged_diff_summary(4096).unwrap(), "");

    fs::write(main_root.join("README.md"), "# kova\nupdated line\n").unwrap();
    fs::write(main_root.join("extra.txt"), "a".repeat(500)).unwrap();
    repo.stage("README.md").unwrap();
    repo.stage("extra.txt").unwrap();

    let full = repo.staged_diff_summary(8192).unwrap();
    assert!(full.contains("README.md"));
    assert!(full.contains("extra.txt"));
    assert!(full.contains("+updated line"));

    let bounded = repo.staged_diff_summary(64).unwrap();
    assert!(bounded.len() <= 64);
    assert_ne!(bounded, "");
    assert_eq!(repo.staged_diff_summary(0).unwrap(), "");
}

#[test]
fn list_worktree_roots_returns_main_first_and_skips_prunable_without_status() {
    let dir = tempfile::tempdir().unwrap();
    let main_root = dir.path().join("repo-main");
    let wt1_path = dir.path().join("wt-alpha");
    let wt2_path = dir.path().join("wt-beta");

    let main_repo = init_main_repo(&main_root);
    let wt1 = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: wt1_path,
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/alpha".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();
    let wt2 = main_repo
        .add_worktree(&WorktreeAddRequest {
            target_path: wt2_path,
            branch_spec: WorktreeBranchSpec::NewBranch {
                branch: "feat/beta".to_owned(),
                base: Some("main".to_owned()),
            },
        })
        .unwrap();

    // Remove wt2's physical directory so Git marks it prunable; list_worktree_roots must skip it.
    fs::remove_dir_all(&wt2.root).unwrap();

    let from_main = main_repo.list_worktree_roots().unwrap();
    assert_eq!(
        from_main,
        vec![main_repo.workdir().to_path_buf(), wt1.root.clone()]
    );

    // Calling from a linked worktree must still return main BASE at index 0.
    let linked_repo = GitRepository::discover(&wt1.root).unwrap();
    let from_linked = linked_repo.list_worktree_roots().unwrap();
    assert_eq!(
        from_linked,
        vec![main_repo.workdir().to_path_buf(), wt1.root]
    );
}
