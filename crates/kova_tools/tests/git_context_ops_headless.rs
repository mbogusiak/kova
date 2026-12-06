//! Git context-menu command integration on an isolated temporary repository.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test setup and assertions"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use kova_tools::git::{DiffTarget, GitContextOperation, GitError, GitRepository};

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

#[test]
fn stages_compares_and_rolls_back_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = GitRepository::init(root).unwrap();
    fs::write(root.join("note.txt"), "first\n").unwrap();
    git(root, &["add", "note.txt"]);
    git(root, &["commit", "-m", "initial"]);
    let first = repo.resolve_revision("HEAD").unwrap();
    fs::write(root.join("note.txt"), "second\n").unwrap();
    repo.run_context_operation(&GitContextOperation::Add("note.txt".to_owned()))
        .unwrap();
    assert_eq!(git(root, &["show", ":note.txt"]), "second");
    let (old, new, diff) = repo
        .diff_for_target(
            "note.txt",
            &DiffTarget::RevisionVsWorktree {
                revision: first.clone(),
            },
        )
        .unwrap();
    assert_eq!(old, "first\n");
    assert_eq!(new, "second\n");
    assert_ne!(diff.hunks.len(), 0);
    assert_eq!(
        repo.revision_contents(&first, "note.txt").unwrap(),
        b"first\n"
    );
    let unconfirmed =
        repo.run_context_operation(&GitContextOperation::Rollback("note.txt".to_owned()));
    assert!(matches!(
        unconfirmed,
        Err(GitError::ConfirmationRequired { ref files }) if files.iter().any(|f| f == "note.txt")
    ));
    assert_eq!(
        fs::read_to_string(root.join("note.txt")).unwrap(),
        "second\n"
    );
    repo.run_context_operation_with_confirmation(
        &GitContextOperation::Rollback("note.txt".to_owned()),
        true,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("note.txt")).unwrap(),
        "first\n"
    );
    assert_eq!(git(root, &["status", "--porcelain"]), "");
}

#[test]
fn file_history_and_stash_respect_path_and_selection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = GitRepository::init(root).unwrap();
    fs::write(root.join("note.txt"), "alpha\n").unwrap();
    git(root, &["add", "note.txt"]);
    git(root, &["commit", "-m", "alpha"]);
    fs::write(root.join("note.txt"), "beta\n").unwrap();
    git(root, &["add", "note.txt"]);
    git(root, &["commit", "-m", "beta"]);
    assert_eq!(repo.file_history("note.txt", 10).unwrap().len(), 2);
    assert_eq!(
        repo.file_history_for_selection("note.txt", Some("beta"), 10, 0)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        repo.commit_log_for_path("note.txt", Some("beta"), 10, 0)
            .unwrap()[0]
            .summary,
        "beta"
    );
    fs::write(root.join("note.txt"), "working\n").unwrap();
    repo.run_context_operation(&GitContextOperation::Stash("context test".to_owned()))
        .unwrap();
    assert_eq!(fs::read_to_string(root.join("note.txt")).unwrap(), "beta\n");
    repo.run_context_operation(&GitContextOperation::Unstash)
        .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("note.txt")).unwrap(),
        "working\n"
    );
}

#[test]
fn merge_and_rebase_require_confirmation_when_worktree_is_dirty() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = GitRepository::init(root).unwrap();
    fs::write(root.join("base.txt"), "base\n").unwrap();
    git(root, &["add", "base.txt"]);
    git(root, &["commit", "-m", "base"]);

    let default_branch = git(root, &["rev-parse", "--abbrev-ref", "HEAD"]);
    git(root, &["checkout", "-b", "feature"]);
    fs::write(root.join("feature.txt"), "from feature\n").unwrap();
    git(root, &["add", "feature.txt"]);
    git(root, &["commit", "-m", "feature commit"]);
    git(root, &["checkout", &default_branch]);

    // Dirty worktree blocks unconfirmed merge and rebase.
    fs::write(root.join("base.txt"), "local dirty edit\n").unwrap();
    assert!(matches!(
        repo.run_context_operation(&GitContextOperation::Merge("feature".to_owned())),
        Err(GitError::ConfirmationRequired { ref files }) if files.iter().any(|f| f == "base.txt")
    ));
    assert!(matches!(
        repo.run_context_operation(&GitContextOperation::Rebase("feature".to_owned())),
        Err(GitError::ConfirmationRequired { ref files }) if files.iter().any(|f| f == "base.txt")
    ));
    assert!(!root.join("feature.txt").exists());

    // Explicit confirmation allows merge on non-conflicting dirty worktree.
    repo.run_context_operation_with_confirmation(
        &GitContextOperation::Merge("feature".to_owned()),
        true,
    )
    .unwrap();
    assert!(root.join("feature.txt").exists());
    assert_eq!(
        fs::read_to_string(root.join("base.txt")).unwrap(),
        "local dirty edit\n"
    );

    // Clean worktree allows merge without confirmation.
    repo.run_context_operation_with_confirmation(
        &GitContextOperation::Rollback("base.txt".to_owned()),
        true,
    )
    .unwrap();
    git(root, &["checkout", "-b", "feature-two"]);
    fs::write(root.join("two.txt"), "two\n").unwrap();
    git(root, &["add", "two.txt"]);
    git(root, &["commit", "-m", "feature two"]);
    git(root, &["checkout", &default_branch]);

    repo.run_context_operation(&GitContextOperation::Merge("feature-two".to_owned()))
        .unwrap();
    assert!(root.join("two.txt").exists());
}
