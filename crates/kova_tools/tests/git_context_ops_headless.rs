//! Git context-menu command integration on an isolated temporary repository.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test setup and assertions"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use kova_tools::git::{DiffTarget, GitContextOperation, GitRepository};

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
    repo.run_context_operation(&GitContextOperation::Rollback("note.txt".to_owned()))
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
