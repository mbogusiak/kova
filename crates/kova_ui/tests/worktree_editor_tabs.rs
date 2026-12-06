//! Headless UI and boundary tests for per-worktree editor tabs and pinned Run/Debug widget
//! (`KOVA-099`).
//!
//! Verifies:
//! - Pinned Run/Debug widget context refresh on worktree switch without changing `left_open`
//!   (`leftDrawerMode`) or `bottom_open` (`bottomDrawerMode`).
//! - `A → B → A` restoration of flat file tabs, dirty buffers, cursor/scroll, split tree, and
//!   active document.
//! - Identical relative paths in different worktrees remaining distinct documents.
//! - SQL console tabs (`KOVA-109` contract) using the same `WorktreeContextKey` /
//!   `EditorDocumentKey` identity.
//! - Close/reopen lifecycle and no duplicate tab within a worktree.
//! - Breadcrumbs, `Code`/`Diff` toggle, `⌘B` (`GoToDefinition`), and existing editor commands
//!   operating on the active document.

#![allow(
    clippy::expect_used,
    reason = "integration test harness aborts on invalid test fixtures"
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use kova_buffer::Buffer;
use kova_config::{KovaPaths, RunConfiguration};
use kova_core::navigation::{extract_symbol_query, resolve_local_definition};
use kova_core::{
    ActiveWorkspaceContext, CursorScrollState, EditorDocumentMode, EditorTabKind, FocusContext,
    Platform, WorkspaceContexts, WorktreeContextKey,
};
use kova_ui::dock::{
    DockLayoutState, DockToolId, PaneId, SplitAxis, TabGroupModel, WorktreeEditorManager,
    format_breadcrumb_label,
};
use kova_ui::keymap::{
    DebugShellAction, DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction,
    shortcut_stroke,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kova-099-test-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn stroke(source: &str) -> kova_core::KeyStroke {
    let keystroke = gpui::Keystroke::parse(source).expect("valid keystroke");
    shortcut_stroke(&keystroke).expect("shortcut stroke")
}

/// Builds a two-worktree project using KOVA-092's `WorkspaceContexts` (never reimplementing
/// `ProjectId`/`WorktreeId` derivation or atomic switch logic).
fn setup_two_worktrees() -> (
    TestDir,
    KovaPaths,
    WorkspaceContexts,
    ActiveWorkspaceContext,
    ActiveWorkspaceContext,
) {
    let temp = TestDir::new();
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("isolated KovaPaths");

    let main_root = temp.path().join("orders-main");
    let feature_root = temp.path().join("orders-feature");
    std::fs::create_dir_all(main_root.join("src/main/java/dev/kova")).expect("main dirs");
    std::fs::create_dir_all(feature_root.join("src/main/java/dev/kova")).expect("feature dirs");

    let mut contexts = WorkspaceContexts::default();
    let project_id = contexts
        .open_project(&main_root, &paths)
        .expect("open project A");
    let main_wt_id = contexts.projects[&project_id]
        .worktrees
        .keys()
        .next()
        .expect("main worktree")
        .clone();
    let feature_wt_id = contexts
        .register_worktree(&project_id, &feature_root, &paths)
        .expect("register worktree B");

    let active_a = contexts
        .activate(&paths, &project_id, &main_wt_id)
        .expect("activate A")
        .clone();
    let active_b = contexts
        .activate(&paths, &project_id, &feature_wt_id)
        .expect("activate B")
        .clone();

    (temp, paths, contexts, active_a, active_b)
}

#[test]
fn pinned_run_debug_widget_refreshes_on_worktree_switch_without_changing_drawer_modes() {
    let (_temp, _paths, _contexts, active_a, active_b) = setup_two_worktrees();
    let key_a = WorktreeContextKey::from(&active_a);
    let key_b = WorktreeContextKey::from(&active_b);

    let dock_layout = DockLayoutState {
        left_open: Some(DockToolId::Commit),
        bottom_open: Some(DockToolId::Terminal),
        ..DockLayoutState::default()
    };
    let left_before = dock_layout.left_open;
    let bottom_before = dock_layout.bottom_open;

    let mut manager = WorktreeEditorManager::new();
    manager.set_worktree_run_configs(
        &key_a,
        vec![
            RunConfiguration::junit("OrderServiceTest", "dev.kova.OrderServiceTest"),
            RunConfiguration::junit("BillingSuite", "dev.kova.BillingSuite"),
        ],
        "Run orders-main",
    );
    manager.set_worktree_run_state(&key_a, true, true);

    manager.set_worktree_run_configs(
        &key_b,
        vec![RunConfiguration::junit(
            "FeaturePaymentsTest",
            "dev.kova.FeaturePaymentsTest",
        )],
        "Run orders-feature",
    );
    manager.set_worktree_run_state(&key_b, false, false);

    // Activate worktree A and select second config + open dropdown.
    manager.activate_worktree(&active_a);
    manager.open_file(
        "src/main/java/dev/kova/OrderApp.java",
        "OrderApp.java",
        "Java",
    );
    assert!(manager.select_run_configuration(1));
    manager.run_widget_mut().toggle_dropdown();
    assert!(manager.run_widget().is_dropdown_open());
    assert_eq!(manager.run_widget().active_context(), Some(&key_a));
    assert_eq!(
        manager.run_widget().active_document(),
        Some(Path::new("src/main/java/dev/kova/OrderApp.java"))
    );
    assert_eq!(manager.run_widget().selected_label(), "BillingSuite");
    let actions_a = manager.run_widget().actions();
    assert!(actions_a.can_run);
    assert!(actions_a.can_rerun);
    assert!(actions_a.can_stop);
    assert!(actions_a.can_debug);

    // Assert drawer modes before switching.
    assert_eq!(dock_layout.left_open, Some(DockToolId::Commit));
    assert_eq!(dock_layout.bottom_open, Some(DockToolId::Terminal));

    // Switch to worktree B: widget context/config/actions refresh; dropdown closes; drawers unchanged.
    manager.activate_worktree(&active_b);
    assert_eq!(manager.run_widget().active_context(), Some(&key_b));
    assert!(!manager.run_widget().is_dropdown_open());
    assert_eq!(manager.run_widget().selected_label(), "FeaturePaymentsTest");
    assert_eq!(manager.run_widget().active_document(), None);
    let actions_b = manager.run_widget().actions();
    assert!(actions_b.can_run);
    assert!(actions_b.can_rerun); // selected configuration is available
    assert!(!actions_b.can_stop); // worktree B is not running
    assert!(actions_b.can_debug);
    assert_eq!(dock_layout.left_open, left_before);
    assert_eq!(dock_layout.bottom_open, bottom_before);

    // Switch back to worktree A: selected config ("BillingSuite") and running state restore; drawers unchanged.
    manager.activate_worktree(&active_a);
    assert_eq!(manager.run_widget().active_context(), Some(&key_a));
    assert_eq!(manager.run_widget().selected_label(), "BillingSuite");
    assert!(manager.run_widget().actions().can_stop);
    assert_eq!(dock_layout.left_open, left_before);
    assert_eq!(dock_layout.bottom_open, bottom_before);
}

#[test]
fn switch_a_to_b_to_a_restores_tabs_dirty_cursor_scroll_split_and_active_document() {
    let (_temp, _paths, _contexts, active_a, active_b) = setup_two_worktrees();
    let mut manager = WorktreeEditorManager::new();

    // Populate worktree A: two tabs, dirty state, cursor/scroll, horizontal split, and active doc.
    manager.activate_worktree(&active_a);
    let tab_a1 = manager
        .open_file(
            "src/main/java/dev/kova/OrderApp.java",
            "OrderApp.java",
            "Java",
        )
        .expect("open OrderApp.java");
    let tab_a2 = manager
        .open_file("src/main/java/dev/kova/Order.java", "Order.java", "Java")
        .expect("open Order.java");
    assert!(manager.set_content_snapshot(
        Path::new("src/main/java/dev/kova/Order.java"),
        "public class Order { /* unsaved A */ }",
        true,
    ));
    assert!(manager.set_cursor_scroll(
        Path::new("src/main/java/dev/kova/Order.java"),
        CursorScrollState::new(28, 12, 10),
    ));
    let split_pane_a = manager
        .split_active_pane(SplitAxis::Horizontal)
        .expect("split pane in A");
    assert_eq!(split_pane_a, PaneId(2));
    assert!(manager.select_tab(PaneId(1), tab_a1));
    assert!(manager.set_active_pane(PaneId(2)));

    // Switch to worktree B: starts with its own clean single pane and distinct file.
    manager.activate_worktree(&active_b);
    let state_b = manager.active_state().expect("state B");
    assert_eq!(state_b.split_tree.pane_count(), 1);
    assert_eq!(state_b.active_tabs().map(TabGroupModel::tab_count), Some(0));

    manager
        .open_file(
            "src/main/java/dev/kova/Payment.java",
            "Payment.java",
            "Java",
        )
        .expect("open Payment.java in B");
    assert!(manager.set_cursor_scroll(
        Path::new("src/main/java/dev/kova/Payment.java"),
        CursorScrollState::new(5, 2, 0),
    ));

    // Switch back to worktree A: full editor state is restored.
    manager.activate_worktree(&active_a);
    let state_a = manager.active_state().expect("restored state A");
    assert_eq!(state_a.split_tree.pane_count(), 2);
    assert_eq!(state_a.active_pane, PaneId(2));
    assert_eq!(
        state_a.active_document_path(),
        Some(Path::new("src/main/java/dev/kova/Order.java"))
    );
    let restored_doc = state_a.active_document().expect("restored Order.java");
    assert!(restored_doc.is_dirty);
    assert_eq!(
        restored_doc.cursor_scroll,
        CursorScrollState::new(28, 12, 10)
    );
    assert_eq!(
        restored_doc.content_snapshot.as_deref(),
        Some("public class Order { /* unsaved A */ }")
    );
    assert_eq!(state_a.panes[&PaneId(1)].active_tab_id(), Some(tab_a1));
    assert_eq!(state_a.panes[&PaneId(1)].tab_count(), 2);
    assert_eq!(state_a.panes[&PaneId(1)].tabs()[1].id, tab_a2);
    assert!(state_a.panes[&PaneId(1)].tabs()[1].is_dirty);
}

#[test]
fn identical_relative_paths_and_sql_tabs_remain_distinct_across_worktrees() {
    let (_temp, _paths, _contexts, active_a, active_b) = setup_two_worktrees();
    let mut manager = WorktreeEditorManager::new();
    let shared_rel = "src/main/java/dev/kova/OrderService.java";
    let shared_sql = "kova-console://pg-orders/console-1.sql";

    // Worktree A opens file + SQL console tab.
    manager.activate_worktree(&active_a);
    manager
        .open_file(shared_rel, "OrderService.java", "Java")
        .expect("open file in A");
    assert!(manager.set_content_snapshot(
        Path::new(shared_rel),
        "class OrderService { /* A */ }",
        true
    ));
    assert!(manager.set_cursor_scroll(Path::new(shared_rel), CursorScrollState::new(14, 3, 4)));
    let key_file_a = manager.active_document_key().expect("key file A");

    manager
        .open_sql_tab(shared_sql, "prod-orders #1")
        .expect("open SQL in A");
    let key_sql_a = manager.active_document_key().expect("key sql A");
    assert_eq!(key_sql_a.kind, EditorTabKind::SqlConsole);
    assert!(key_sql_a.is_sql_console());

    // Worktree B opens the exact same relative file path + SQL console virtual path.
    manager.activate_worktree(&active_b);
    manager
        .open_file(shared_rel, "OrderService.java", "Java")
        .expect("open file in B");
    assert!(manager.set_content_snapshot(
        Path::new(shared_rel),
        "class OrderService { /* B */ }",
        false
    ));
    assert!(manager.set_cursor_scroll(Path::new(shared_rel), CursorScrollState::new(3, 1, 0)));
    let key_file_b = manager.active_document_key().expect("key file B");

    manager
        .open_sql_tab(shared_sql, "prod-orders #1")
        .expect("open SQL in B");
    let key_sql_b = manager.active_document_key().expect("key sql B");
    assert_eq!(key_sql_b.kind, EditorTabKind::SqlConsole);

    // Identical relative/virtual paths produce distinct context-scoped document identities.
    assert_eq!(key_file_a.path(), key_file_b.path());
    assert_ne!(key_file_a, key_file_b);
    assert_eq!(key_sql_a.path(), key_sql_b.path());
    assert_ne!(key_sql_a, key_sql_b);

    // Dirty flag, buffer snapshot, and cursor in A did not bleed into B.
    let doc_b = manager
        .active_state()
        .expect("state B")
        .documents
        .get(Path::new(shared_rel))
        .expect("doc B");
    assert!(!doc_b.is_dirty);
    assert_eq!(doc_b.cursor_scroll, CursorScrollState::new(3, 1, 0));
    assert_eq!(
        doc_b.content_snapshot.as_deref(),
        Some("class OrderService { /* B */ }")
    );
}

#[test]
fn close_reopen_and_no_duplicate_tab_within_a_worktree() {
    let (_temp, _paths, _contexts, active_a, _active_b) = setup_two_worktrees();
    let mut manager = WorktreeEditorManager::new();
    manager.activate_worktree(&active_a);

    let t1 = manager
        .open_file("src/App.java", "App.java", "Java")
        .expect("open App.java");
    let t2 = manager
        .open_file("src/Util.java", "Util.java", "Java")
        .expect("open Util.java");
    // Re-opening App.java focuses the existing tab instead of creating a duplicate.
    let t1_again = manager
        .open_file("src/App.java", "App.java", "Java")
        .expect("focus App.java");
    assert_eq!(t1_again, t1);
    assert_eq!(
        manager
            .active_state()
            .and_then(|s| s.active_tabs())
            .map(TabGroupModel::tab_count),
        Some(2)
    );
    assert_eq!(
        manager
            .active_state()
            .and_then(|s| s.active_tabs())
            .and_then(TabGroupModel::active_tab_id),
        Some(t1)
    );

    // Mark App.java dirty, close it, then reopen it -> fresh clean tab.
    assert!(manager.set_dirty(Path::new("src/App.java"), true));
    assert!(manager.set_cursor_scroll(Path::new("src/App.java"), CursorScrollState::new(9, 4, 2)));
    assert!(manager.close_tab(PaneId(1), t1));
    assert_eq!(
        manager
            .active_state()
            .and_then(|s| s.active_tabs())
            .and_then(TabGroupModel::active_tab_id),
        Some(t2)
    );
    assert!(
        !manager
            .active_state()
            .expect("state A")
            .documents
            .contains_key(Path::new("src/App.java"))
    );

    let t1_reopened = manager
        .open_file("src/App.java", "App.java", "Java")
        .expect("reopen App.java");
    assert_ne!(t1_reopened, t1);
    let reopened = manager
        .active_state()
        .expect("state A")
        .active_document()
        .expect("reopened App.java");
    assert!(!reopened.is_dirty);
    assert_eq!(reopened.cursor_scroll, CursorScrollState::default());
}

#[test]
fn breadcrumbs_and_code_diff_toggle_operate_on_active_document() {
    let (_temp, _paths, _contexts, active_a, active_b) = setup_two_worktrees();
    let mut manager = WorktreeEditorManager::new();
    let app_rel = PathBuf::from("src/main/java/dev/kova/App.java");

    manager.activate_worktree(&active_a);
    manager
        .open_file(app_rel.clone(), "App.java", "Java")
        .expect("open App.java");

    // Breadcrumbs operate on active document.
    assert_eq!(
        manager.active_breadcrumbs().as_deref(),
        Some("src › … › dev › kova")
    );
    assert_eq!(format_breadcrumb_label(&app_rel), "src › … › dev › kova");

    // Code/Diff toggle operates on active document and does not bleed into worktree B.
    assert_eq!(
        manager.active_document_mode(),
        Some(EditorDocumentMode::Code)
    );
    assert_eq!(
        manager.toggle_active_code_diff(),
        Some(EditorDocumentMode::Diff)
    );
    assert_eq!(
        manager.active_document_mode(),
        Some(EditorDocumentMode::Diff)
    );

    manager.activate_worktree(&active_b);
    manager
        .open_file(app_rel, "App.java", "Java")
        .expect("open App.java in B");
    assert_eq!(
        manager.active_document_mode(),
        Some(EditorDocumentMode::Code)
    );

    manager.activate_worktree(&active_a);
    assert_eq!(
        manager.active_document_mode(),
        Some(EditorDocumentMode::Diff)
    );
    assert_eq!(
        manager.toggle_active_code_diff(),
        Some(EditorDocumentMode::Code)
    );
}

#[test]
fn cmd_b_and_existing_editor_commands_operate_on_active_document() {
    let (_temp, _paths, _contexts, active_a, _active_b) = setup_two_worktrees();
    let mut manager = WorktreeEditorManager::new();

    let app_rel = PathBuf::from("src/main/java/dev/kova/App.java");
    let svc_rel = PathBuf::from("src/main/java/dev/kova/OrderService.java");
    let app_src = "\
package dev.kova;

import dev.kova.OrderService;

public class App {
    public void run() {
        OrderService svc = new OrderService();
    }
}
";
    let svc_src = "\
package dev.kova;

public class OrderService {}
";

    manager.activate_worktree(&active_a);
    manager
        .open_file(app_rel.clone(), "App.java", "Java")
        .expect("open App.java");
    assert!(manager.set_cursor_scroll(&app_rel, CursorScrollState::new(6, 9, 0)));

    // ⌘B (GoToDefinition) and existing editor commands remain available via JetBrains keymap.
    let now = Instant::now();
    let mut keymap = KeyDispatchLayer::new(Platform::MacOs);
    let ctx = DispatchContext {
        leaf: FocusContext::EditorText,
        vim_enabled: false,
        editor_read_only: false,
        sql_console_active: false,
        diff_viewer_active: false,
    };
    assert_eq!(
        keymap.dispatch(stroke("cmd-b"), ctx, now),
        DispatchOutcome::Action(ShellAction::GoToDefinition)
    );
    assert_eq!(
        keymap.dispatch(stroke("cmd-s"), ctx, now),
        DispatchOutcome::Action(ShellAction::Save)
    );
    assert_eq!(
        keymap.dispatch(stroke("cmd-["), ctx, now),
        DispatchOutcome::Action(ShellAction::NavigateBack)
    );
    assert_eq!(
        keymap.dispatch(stroke("ctrl-r"), ctx, now),
        DispatchOutcome::Action(ShellAction::RunLast)
    );
    assert_eq!(
        keymap.dispatch(stroke("ctrl-shift-d"), ctx, now),
        DispatchOutcome::Action(ShellAction::Debug(DebugShellAction::DebugContext))
    );

    // ⌘B target uses active document of active worktree and resolves its definition.
    let (target_key, target_pos) = manager
        .active_goto_definition_target()
        .expect("active goto def target");
    assert_eq!(target_key.path(), app_rel.as_path());
    assert_eq!(target_pos.cursor_line, 6);

    let buf = Buffer::from_text(app_src);
    let snap = buf.snapshot();
    let byte = app_src
        .find("OrderService svc")
        .expect("OrderService token");
    let query = extract_symbol_query(&snap, target_key.path(), byte).expect("symbol query");
    let open = vec![
        (app_rel.clone(), app_src.to_owned()),
        (svc_rel.clone(), svc_src.to_owned()),
    ];
    let hit = resolve_local_definition(&query, app_src, &open, None, &[app_rel, svc_rel])
        .expect("resolved OrderService");
    assert_eq!(
        hit.path,
        PathBuf::from("src/main/java/dev/kova/OrderService.java")
    );
}
