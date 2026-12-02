//! Headless `gix` integration tests for `KOVA-080`: partial stage/revert, 3-way merge
//! conflict stages & resolution, and commit log / file diffs on temporary repositories.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test harness: failures must abort the test with context"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use kova_tools::git::{
    ChangeKind, CommitSignature, ConflictChoice, DiffTarget, GitError, GitRepository,
    LineChangeKind, MergeModel,
};

fn sig(name: &str) -> CommitSignature {
    CommitSignature {
        name: name.to_owned(),
        email: format!("{}@example.com", name.to_lowercase()),
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn run_git_status_ok(dir: &Path, args: &[&str], expect_success: bool) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .expect("git binary must exist for conflict test setup");
    if expect_success {
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn stage_hunk_and_revert_hunk_operate_independently_on_multi_hunk_file() {
    let dir = tempfile::tempdir().unwrap();
    let repo = GitRepository::init(dir.path()).unwrap();

    let base = "line1\nline2\nline3\nline4\nline5\nline6\nline7\n";
    write(dir.path(), "App.java", base);
    repo.stage("App.java").unwrap();
    repo.commit("Initial", Some(&sig("Ada"))).unwrap();

    // Create two separate hunks (line2 -> LINE2, line6 -> LINE6).
    let modified = "line1\nLINE2\nline3\nline4\nline5\nLINE6\nline7\n";
    write(dir.path(), "App.java", modified);

    let (_, _, full_diff) = repo
        .diff_for_target("App.java", &DiffTarget::IndexVsWorktree)
        .unwrap();
    assert_eq!(full_diff.hunks.len(), 2);

    // Stage only hunk 0 (LINE2); hunk 1 (LINE6) remains unstaged.
    repo.stage_hunk("App.java", 0).unwrap();
    let staged_text = String::from_utf8(repo.index_contents("App.java").unwrap().unwrap()).unwrap();
    assert_eq!(
        staged_text,
        "line1\nLINE2\nline3\nline4\nline5\nline6\nline7\n"
    );

    let statuses = repo.status().unwrap();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].staged, Some(ChangeKind::Modified));
    assert_eq!(statuses[0].unstaged, Some(ChangeKind::Modified));

    // Only one hunk remains between index and worktree (LINE6).
    let (_, _, remaining_diff) = repo
        .diff_for_target("App.java", &DiffTarget::IndexVsWorktree)
        .unwrap();
    assert_eq!(remaining_diff.hunks.len(), 1);

    // Revert that remaining hunk on disk; worktree now matches index.
    repo.revert_hunk("App.java", 0).unwrap();
    let worktree_after_revert = fs::read_to_string(dir.path().join("App.java")).unwrap();
    assert_eq!(worktree_after_revert, staged_text);

    let statuses_after = repo.status().unwrap();
    assert_eq!(statuses_after.len(), 1);
    assert_eq!(statuses_after[0].staged, Some(ChangeKind::Modified));
    assert_eq!(statuses_after[0].unstaged, None);

    assert!(matches!(
        repo.stage_hunk("App.java", 5),
        Err(GitError::InvalidHunkIndex { index: 5, count: 0 })
    ));
}

#[test]
fn conflict_stages_merge_model_and_mark_resolved_clear_merge_conflict() {
    let dir = tempfile::tempdir().unwrap();
    run_git_status_ok(dir.path(), &["init", "-b", "main"], true);
    write(dir.path(), "config.txt", "top\nvalue = base\nbottom\n");
    run_git_status_ok(dir.path(), &["add", "config.txt"], true);
    run_git_status_ok(dir.path(), &["commit", "-m", "base"], true);

    run_git_status_ok(dir.path(), &["checkout", "-b", "feature"], true);
    write(dir.path(), "config.txt", "top\nvalue = theirs\nbottom\n");
    run_git_status_ok(dir.path(), &["add", "config.txt"], true);
    run_git_status_ok(dir.path(), &["commit", "-m", "theirs"], true);

    run_git_status_ok(dir.path(), &["checkout", "main"], true);
    write(dir.path(), "config.txt", "top\nvalue = ours\nbottom\n");
    run_git_status_ok(dir.path(), &["add", "config.txt"], true);
    run_git_status_ok(dir.path(), &["commit", "-m", "ours"], true);

    // Trigger a genuine 3-way merge conflict in index (stages 1, 2, 3) and worktree markers.
    run_git_status_ok(dir.path(), &["merge", "feature"], false);

    let repo = GitRepository::discover(dir.path()).unwrap();
    let statuses = repo.status().unwrap();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].unstaged, Some(ChangeKind::Conflicted));

    let stages = repo.conflict_stages("config.txt").unwrap();
    assert_eq!(stages.base.as_deref(), Some("top\nvalue = base\nbottom\n"));
    assert_eq!(stages.ours.as_deref(), Some("top\nvalue = ours\nbottom\n"));
    assert_eq!(
        stages.theirs.as_deref(),
        Some("top\nvalue = theirs\nbottom\n")
    );
    assert!(stages.worktree.contains("<<<<<<<"));

    let mut model = MergeModel::from_stages(&stages);
    assert_eq!(model.hunks().len(), 1);
    assert_eq!(model.unresolved_count(), 1);
    model.accept_all(ConflictChoice::Both);
    assert!(model.is_resolved());

    let resolved = model.build_result();
    assert_eq!(resolved, "top\nvalue = ours\nvalue = theirs\nbottom\n");

    repo.mark_resolved("config.txt", &resolved).unwrap();
    let after = repo.status().unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].staged, Some(ChangeKind::Modified));
    assert_eq!(after[0].unstaged, None);
    assert_eq!(
        fs::read_to_string(dir.path().join("config.txt")).unwrap(),
        resolved
    );
}

#[test]
fn commit_log_files_and_commit_file_diff_handle_root_and_follow_up_commits() {
    let dir = tempfile::tempdir().unwrap();
    let repo = GitRepository::init(dir.path()).unwrap();

    // Unborn repository returns empty log.
    assert_eq!(repo.commit_log(20, 0).unwrap(), Vec::new());

    write(
        dir.path(),
        "src/Hello.java",
        "class Hello {\n    int v = 1;\n}\n",
    );
    repo.stage("src/Hello.java").unwrap();
    let c1 = repo.commit("Initial import", Some(&sig("Ada"))).unwrap();

    write(
        dir.path(),
        "src/Hello.java",
        "class Hello {\n    int v = 2;\n}\n",
    );
    write(dir.path(), "README.md", "# Demo\n");
    repo.stage("src/Hello.java").unwrap();
    repo.stage("README.md").unwrap();
    let c2 = repo
        .commit("Update Hello and add README", Some(&sig("Grace")))
        .unwrap();

    let log_page = repo.commit_log(10, 0).unwrap();
    assert_eq!(log_page.len(), 2);
    assert_eq!(log_page[0].id, c2.id);
    assert_eq!(log_page[0].author, "Grace");
    assert_eq!(log_page[0].parent_ids, vec![c1.id.clone()]);
    assert_ne!(log_page[0].refs, Vec::<String>::new());
    assert_eq!(log_page[1].id, c1.id);
    assert_eq!(log_page[1].parent_ids, Vec::<String>::new());

    // Pagination offset works cleanly.
    let second_page = repo.commit_log(10, 1).unwrap();
    assert_eq!(second_page.len(), 1);
    assert_eq!(second_page[0].id, c1.id);

    // Root commit files & diff against empty tree.
    let c1_files = repo.commit_files(&c1.id).unwrap();
    assert_eq!(c1_files.len(), 1);
    assert_eq!(c1_files[0].path, "src/Hello.java");
    assert_eq!(c1_files[0].kind, ChangeKind::Added);
    let root_diff = repo.commit_file_diff(&c1.id, "src/Hello.java").unwrap();
    assert_eq!(root_diff.hunks.len(), 1);
    assert_eq!(root_diff.hunks[0].kind, LineChangeKind::Added);

    // Second commit files & diff against parent.
    let c2_files = repo.commit_files(&c2.id).unwrap();
    assert_eq!(c2_files.len(), 2);
    let hello_diff = repo.commit_file_diff(&c2.id, "src/Hello.java").unwrap();
    assert_eq!(hello_diff.hunks.len(), 1);
    assert_eq!(hello_diff.hunks[0].kind, LineChangeKind::Modified);

    assert!(matches!(
        repo.commit_files("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
        Err(GitError::CommitNotFound(_))
    ));
}
