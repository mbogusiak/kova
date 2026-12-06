//! Headless UI and boundary tests for `KOVA-098`:
//! - Pinned *Changed files* per worktree with stale `(worktree_id, epoch)` rejection
//! - Read-only classification & mutation guard for `External Libraries`, `node_modules`, `Dart Packages`
//! - Per-worktree tab deduplication and independent document isolation
//! - Zero Git state leak across repositories/worktrees (`CommitPanelModel`, `GitLogModel`, AI message, diff/merge keys)
//! - `BuildTools` (`KOVA-087`) reachability per worktree without introducing any extra column.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration test setup and assertions"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use kova_config::KovaPaths;
use kova_core::{EditorTabKind, WorktreeId};
use kova_tools::git::{
    ChangeKind, CommitFileChange, CommitLogEntry, DiffLine, DiffLineKind, FileStatus,
};
use kova_ui::{
    BUILD_TOOLS_TAB_KEY, BuildToolsEntryPoint, BuildToolsState, CommitPanelModel, DiffSource,
    DockLayoutState, FileIconKind, GitLogModel, NewEntryKind, NewProjectItemState, PaneId,
    PinnedChangedFilesModel, ProjectNode, ProjectNodeKind, ProjectTreeModel, ReadOnlyTreeRootKind,
    TabGroupModel, WorktreeDocumentKey, is_read_only_tree_path, merge_tab_key_for_worktree,
    open_build_tools_in_center_tabs, read_only_root_kind,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("kova-098-{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn make_worktree_id(root: &Path) -> WorktreeId {
    fs::create_dir_all(root).unwrap();
    let paths = KovaPaths::from_roots(
        root.join(".kova-config"),
        root.join(".kova-data"),
        root.join(".kova-cache"),
    )
    .unwrap();
    WorktreeId::from_root(root, &paths).unwrap()
}

fn file_status(path: &str, staged: Option<ChangeKind>, unstaged: Option<ChangeKind>) -> FileStatus {
    FileStatus {
        path: path.to_owned(),
        staged,
        unstaged,
    }
}

fn project_file_node(id: u64, path: &str, depth: u16) -> ProjectNode {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_owned();
    ProjectNode {
        node_id: id,
        path: PathBuf::from(path),
        name,
        depth,
        kind: ProjectNodeKind::File {
            lang_hint: "·".to_owned(),
        },
        is_kova_config: false,
        is_root: false,
        root_path_hint: None,
        is_git_ignored: false,
        is_read_only: false,
        icon_kind: FileIconKind::Generic,
    }
}

fn project_dir_node(id: u64, path: &str, depth: u16) -> ProjectNode {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_owned();
    ProjectNode {
        node_id: id,
        path: PathBuf::from(path),
        name,
        depth,
        kind: ProjectNodeKind::Directory { expanded: true },
        is_kova_config: false,
        is_root: false,
        root_path_hint: None,
        is_git_ignored: false,
        is_read_only: false,
        icon_kind: FileIconKind::Generic,
    }
}

#[test]
fn pinned_changed_files_ignores_stale_worktree_and_epoch() {
    let dir = TempDirGuard::new("pinned");
    let wt_a = make_worktree_id(&dir.path().join("wt-alpha"));
    let wt_b = make_worktree_id(&dir.path().join("wt-beta"));

    let mut pinned = PinnedChangedFilesModel::new();
    let epoch_a = pinned.reset_for_worktree(Some(wt_a.clone()));
    assert!(pinned.apply_status(
        Some(&wt_a),
        epoch_a,
        vec![file_status("src/a.rs", None, Some(ChangeKind::Modified))],
    ));
    assert_eq!(pinned.changed_count(), 1);
    assert_eq!(pinned.entries()[0].path, "src/a.rs");

    // Switching A -> B clears immediately and bumps epoch.
    let epoch_b = pinned.reset_for_worktree(Some(wt_b.clone()));
    assert_ne!(epoch_a, epoch_b);
    assert!(pinned.is_empty());

    // Late async status from worktree A is rejected.
    assert!(!pinned.apply_status(
        Some(&wt_a),
        epoch_a,
        vec![file_status("src/stale_a.rs", Some(ChangeKind::Added), None)],
    ));
    assert!(pinned.is_empty());

    // Stale epoch for worktree B is also rejected.
    assert!(!pinned.apply_status(
        Some(&wt_b),
        epoch_a,
        vec![file_status(
            "src/wrong_epoch.rs",
            None,
            Some(ChangeKind::Modified)
        )],
    ));
    assert!(pinned.is_empty());

    // Matching (wt_b, epoch_b) succeeds.
    assert!(pinned.apply_status(
        Some(&wt_b),
        epoch_b,
        vec![
            file_status("src/b1.rs", Some(ChangeKind::Added), None),
            file_status("src/b2.rs", None, Some(ChangeKind::Modified)),
        ],
    ));
    assert_eq!(pinned.changed_count(), 2);
    assert_eq!(
        pinned.select_index(1).map(|e| e.path.as_str()),
        Some("src/b2.rs")
    );
}

#[test]
fn project_tree_marks_external_libraries_node_modules_and_dart_packages_read_only() {
    assert_eq!(
        read_only_root_kind(Path::new("External Libraries/jdk-21/String.java")),
        Some(ReadOnlyTreeRootKind::ExternalLibraries)
    );
    assert_eq!(
        read_only_root_kind(Path::new("node_modules/react/index.js")),
        Some(ReadOnlyTreeRootKind::NodeModules)
    );
    assert_eq!(
        read_only_root_kind(Path::new("Dart Packages/http/lib/http.dart")),
        Some(ReadOnlyTreeRootKind::DartPackages)
    );
    assert_eq!(
        read_only_root_kind(Path::new(".dart_tool/package_config.json")),
        Some(ReadOnlyTreeRootKind::DartPackages)
    );
    assert!(!is_read_only_tree_path(Path::new("src/main.rs")));

    let tree = ProjectTreeModel::from_nodes(vec![
        project_dir_node(1, "src", 0),
        project_file_node(2, "src/lib.rs", 1),
        project_dir_node(3, "External Libraries", 0),
        project_file_node(4, "External Libraries/jdk/Object.java", 1),
        project_dir_node(5, "node_modules", 0),
        project_file_node(6, "node_modules/pkg/index.js", 1),
        project_dir_node(7, "Dart Packages", 0),
        project_file_node(8, "Dart Packages/meta/meta.dart", 1),
    ]);

    let rows = tree.visible_rows();
    let by_path = |p: &str| rows.iter().find(|n| n.path == Path::new(p)).unwrap();
    assert!(!by_path("src").is_read_only);
    assert!(!by_path("src/lib.rs").is_read_only);
    assert!(by_path("External Libraries").is_read_only);
    assert!(by_path("External Libraries/jdk/Object.java").is_read_only);
    assert!(by_path("node_modules").is_read_only);
    assert!(by_path("node_modules/pkg/index.js").is_read_only);
    assert!(by_path("Dart Packages").is_read_only);
    assert!(by_path("Dart Packages/meta/meta.dart").is_read_only);

    // Creating new files or folders under read-only roots is rejected by NewProjectItemState.
    let dir = TempDirGuard::new("readonly");
    for ro_base in [
        "External Libraries",
        "node_modules",
        "Dart Packages",
        ".dart_tool",
    ] {
        fs::create_dir_all(dir.path().join(ro_base)).unwrap();
        let mut modal = NewProjectItemState::default();
        modal.open(NewEntryKind::File, PathBuf::from(ro_base));
        for ch in "hack.txt".chars() {
            let mut ks = gpui::Keystroke::parse(&ch.to_string()).unwrap();
            ks.key_char = Some(ch.to_string());
            let _ = modal.handle_key(&ks);
        }
        let err = modal
            .validate_and_resolve(Some(dir.path()))
            .expect_err("read-only root must reject creation");
        assert!(
            err.contains("read-only"),
            "unexpected error for {ro_base}: {err}"
        );
    }
}

#[test]
fn worktree_document_isolation_and_tab_dedup() {
    let dir = TempDirGuard::new("docs");
    let wt_a = make_worktree_id(&dir.path().join("wt-a"));
    let wt_b = make_worktree_id(&dir.path().join("wt-b"));

    let key_a = WorktreeDocumentKey::new(Some(wt_a.clone()), "src/lib.rs");
    let key_b = WorktreeDocumentKey::new(Some(wt_b.clone()), "src/lib.rs");
    assert_ne!(key_a, key_b);

    let mut group = TabGroupModel::new(PaneId(1));

    // Selecting src/lib.rs twice in worktree A activates the existing tab without duplicating.
    let tab_a1 = group.open_or_focus_in_worktree(&key_a, "lib.rs", "Rust", EditorTabKind::File);
    let tab_a2 = group.open_or_focus_in_worktree(&key_a, "lib.rs", "Rust", EditorTabKind::File);
    assert_eq!(tab_a1, tab_a2);
    assert_eq!(group.tab_count(), 1);
    assert_eq!(group.active_tab_id(), Some(tab_a1));

    // Mark worktree A's tab dirty.
    group.set_dirty(tab_a1, true);

    // Opening the same relative path src/lib.rs in worktree B creates an independent tab.
    let tab_b = group.open_or_focus_in_worktree(&key_b, "lib.rs", "Rust", EditorTabKind::File);
    assert_ne!(tab_a1, tab_b);
    assert_eq!(group.tab_count(), 2);
    assert_eq!(group.active_tab_id(), Some(tab_b));

    // Dirty flag is isolated per worktree tab.
    assert!(group.find_by_document_key(&key_a).unwrap().is_dirty);
    assert!(!group.find_by_document_key(&key_b).unwrap().is_dirty);

    // Diff and merge virtual keys are also isolated per worktree.
    let diff = DiffSource::LocalChanges {
        path: "src/lib.rs".to_owned(),
    };
    assert_ne!(
        diff.tab_key_for_worktree(Some(&wt_a)),
        diff.tab_key_for_worktree(Some(&wt_b))
    );
    assert_ne!(
        merge_tab_key_for_worktree(Some(&wt_a), "src/lib.rs"),
        merge_tab_key_for_worktree(Some(&wt_b), "src/lib.rs")
    );
}

#[test]
fn commit_panel_no_state_leak_across_repos() {
    let dir = TempDirGuard::new("git-iso-commit");
    let wt_a = make_worktree_id(&dir.path().join("repo-a"));
    let wt_b = make_worktree_id(&dir.path().join("repo-b"));

    let mut commit = CommitPanelModel::new();
    let epoch_a = commit.reset_for_worktree(Some(wt_a.clone()));
    assert!(commit.apply_status_for(
        Some(&wt_a),
        epoch_a,
        "feat/repo-a".to_owned(),
        vec![file_status("a.rs", Some(ChangeKind::Modified), None)],
    ));
    assert!(commit.apply_diff_for(
        Some(&wt_a),
        epoch_a,
        "a.rs".to_owned(),
        vec![DiffLine {
            kind: DiffLineKind::Added,
            text: "repo A change".to_owned(),
        }],
    ));
    assert!(commit.begin_ai_message());
    assert!(commit.is_ai_generating());

    // Switch to repo B while repo A's AI message & status/diff tasks are still in flight.
    let epoch_b = commit.reset_for_worktree(Some(wt_b.clone()));
    assert_eq!(commit.branch(), "");
    assert_eq!(commit.entries(), []);
    assert_eq!(commit.diff_lines(), []);
    assert!(!commit.is_ai_generating());

    // User starts typing a commit message in repo B.
    commit.message_mut().set_text("wip in repo B");

    // Stale async callbacks from repo A MUST be rejected without mutating repo B.
    assert!(!commit.apply_status_for(
        Some(&wt_a),
        epoch_a,
        "feat/repo-a".to_owned(),
        vec![file_status("leaked.rs", Some(ChangeKind::Added), None)],
    ));
    assert!(!commit.apply_diff_for(
        Some(&wt_a),
        epoch_a,
        "leaked.rs".to_owned(),
        vec![DiffLine {
            kind: DiffLineKind::Added,
            text: "leaked diff".to_owned(),
        }],
    ));
    assert!(!commit.apply_ai_message_for(
        Some(&wt_a),
        epoch_a,
        Ok("feat: leaked AI message from repo A".to_owned()),
    ));

    assert_eq!(commit.branch(), "");
    assert_eq!(commit.entries(), []);
    assert_eq!(commit.diff_lines(), []);
    assert_eq!(commit.message().text(), "wip in repo B");

    // Valid updates for repo B apply cleanly.
    assert!(commit.apply_status_for(
        Some(&wt_b),
        epoch_b,
        "main".to_owned(),
        vec![file_status("b.rs", Some(ChangeKind::Added), None)],
    ));
    assert_eq!(commit.branch(), "main");
    assert_eq!(commit.entries().len(), 1);
    assert_eq!(commit.entries()[0].path, "b.rs");
}

#[test]
fn git_log_no_state_leak_across_repos() {
    let dir = TempDirGuard::new("git-iso-log");
    let wt_a = make_worktree_id(&dir.path().join("repo-a"));
    let wt_b = make_worktree_id(&dir.path().join("repo-b"));

    let mut log = GitLogModel::new();
    let log_epoch_a = log.reset_for_worktree(Some(wt_a.clone()));
    let entry_a = CommitLogEntry {
        id: "aaaaaaa1111111".to_owned(),
        short_id: "aaaaaaa".to_owned(),
        summary: "commit in repo A".to_owned(),
        author: "Alice".to_owned(),
        email: "alice@example.com".to_owned(),
        time_seconds: 1_700_000_000,
        utc_offset_seconds: 0,
        parent_ids: Vec::new(),
        refs: vec!["feat/repo-a".to_owned()],
    };
    assert!(log.apply_page_for(Some(&wt_a), log_epoch_a, 0, vec![entry_a.clone()], 50));
    assert_eq!(log.entries().len(), 1);

    let log_epoch_b = log.reset_for_worktree(Some(wt_b.clone()));
    assert_eq!(log.entries(), []);
    assert_eq!(log.files(), []);

    // Stale page and commit files from repo A are rejected.
    assert!(!log.apply_page_for(Some(&wt_a), log_epoch_a, 0, vec![entry_a], 50));
    assert!(!log.set_files_for(
        Some(&wt_a),
        log_epoch_a,
        "aaaaaaa1111111",
        vec![CommitFileChange {
            path: "a.rs".to_owned(),
            old_path: None,
            kind: ChangeKind::Modified,
        }],
    ));
    assert_eq!(log.entries(), []);
    assert_eq!(log.files(), []);

    let entry_b = CommitLogEntry {
        id: "bbbbbbb2222222".to_owned(),
        short_id: "bbbbbbb".to_owned(),
        summary: "commit in repo B".to_owned(),
        author: "Bob".to_owned(),
        email: "bob@example.com".to_owned(),
        time_seconds: 1_700_000_100,
        utc_offset_seconds: 0,
        parent_ids: Vec::new(),
        refs: vec!["main".to_owned()],
    };
    assert!(log.apply_page_for(Some(&wt_b), log_epoch_b, 0, vec![entry_b], 50));
    assert!(log.set_files_for(
        Some(&wt_b),
        log_epoch_b,
        "bbbbbbb2222222",
        vec![CommitFileChange {
            path: "b.rs".to_owned(),
            old_path: None,
            kind: ChangeKind::Added,
        }],
    ));
    assert_eq!(log.entries().len(), 1);
    assert_eq!(log.entries()[0].short_id, "bbbbbbb");
    assert_eq!(log.files().len(), 1);
    assert_eq!(log.files()[0].path, "b.rs");
}

#[test]
fn build_tools_actions_reachable_without_extra_column() {
    let dir = TempDirGuard::new("build-tools");
    let wt_maven = dir.path().join("wt-maven");
    fs::create_dir_all(&wt_maven).unwrap();
    fs::write(
        wt_maven.join("pom.xml"),
        r"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.kova</groupId>
  <artifactId>demo-service</artifactId>
  <version>1.0.0</version>
</project>",
    )
    .unwrap();

    let mut build_tools = BuildToolsState::default();
    build_tools.reload(Some(wt_maven.clone()));
    assert!(build_tools.project().is_some());
    assert_eq!(build_tools.root(), Some(wt_maven.as_path()));
    assert_ne!(build_tools.flattened_rows(), Vec::new());

    // Opening BuildTools from TopBarBuildMenu or FindAction uses the center editor tab host
    // without adding any new left/right dock column.
    let mut tabs = TabGroupModel::new(PaneId(1));
    let mut layout = DockLayoutState::default();
    let left_before = layout.left_open;
    let right_before = layout.right_open;

    let tab_from_menu = open_build_tools_in_center_tabs(
        &mut tabs,
        &mut layout,
        BuildToolsEntryPoint::TopBarBuildMenu,
    );
    let tab_from_find =
        open_build_tools_in_center_tabs(&mut tabs, &mut layout, BuildToolsEntryPoint::FindAction);
    assert_eq!(tab_from_menu, tab_from_find);
    assert_eq!(tabs.tab_count(), 1);
    assert_eq!(
        tabs.active_tab().and_then(|t| t.path.as_deref()),
        Some(Path::new(BUILD_TOOLS_TAB_KEY))
    );
    assert_eq!(layout.left_open, left_before);
    assert_eq!(layout.right_open, right_before);
}
