//! Integrated UI QA smoke and guardrail regression suite for the Herdr × `IntelliJ`
//! Worktree IDE (`KOVA-116`, AC 2 & AC 3).
//!
//! Verifies:
//! - Small (`1024×680`, `1280×720`) and large (`1440×900`, `1920×1080`, `2560×1440`) viewport
//!   layout geometry and dark/light Aether theme tokens.
//! - Single-row 44 px worktree top bar (never wraps even with 12 worktrees) and 26 px status bar.
//! - Bottom drawer closed at startup; opening `Run`/`Debug`/`DatabaseResults` preserves `left_open`.
//! - Strict exclusion of Run/Test/Debug from Mini-Herdr and no global AI chat outside a worktree.
//! - Max one DB tree and no fifth DB column (`Database` strictly in `DockSide::Left`, mutually
//!   exclusive with `Files`/`Git`, empty right stripe).
//! - Shortcut guardrails on macOS and Linux (zero duplicate effective bindings, `⌘K`, `⌘⇧K`, `⇧⇧`,
//!   contextual `⌘⇧F`, tool & modal bindings).
//! - No duplicate file or SQL console tabs within a worktree.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "integration QA suite asserts exact layout, token, shortcut, and tab invariants"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use kova_config::KovaPaths;
use kova_core::keymap::presets::jetbrains_keymap_layer_ref;
use kova_core::{
    ActiveWorkspaceContext, FocusContext, Platform, ProjectId, WorkspaceContexts, WorktreeId,
};
use kova_theme::{AetherTheme, BuiltinTheme};
use kova_ui::app_menu::menu_key_bindings;
use kova_ui::dock::focus::{LEFT_STRIPE_WIDTH_PX, RIGHT_STRIPE_WIDTH_PX};
use kova_ui::dock::{
    DockLayoutState, DockSide, DockToolId, FocusedRegion, LayoutDensity, LeftPanelMode,
    PROJECT_RAIL_WIDTH_PX, PaneId, ProjectRailModel, RIGHT_STRIPE_BOTTOM_TOOLS,
    RIGHT_STRIPE_TOP_TOOLS, STATUSBAR_HEIGHT_PX, SplitTree, TITLEBAR_HEIGHT_PX, TabGroupModel,
    WORKTREE_BAR_HEIGHT_PX, WorktreeEditorManager, compute_region_rects,
};
use kova_ui::keymap::{
    DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction, shortcut_stroke,
};
use kova_ui::{
    KovaTheme, MiniHerdrLaunchItem, MiniHerdrPanelModel, MiniHerdrTabKind, WorktreeAccentSlot,
    WorktreeAgentStatus, WorktreeBarItem, WorktreeBarSnapshot, WorktreeTopBarModel, hsla_from_rgba,
};

fn test_base_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("kova-116-ui-qa-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    })
}

fn test_paths() -> KovaPaths {
    let base = test_base_dir();
    KovaPaths::from_roots(base.join("config"), base.join("data"), base.join("cache"))
        .expect("isolated KovaPaths")
}

fn pid(raw: &str) -> ProjectId {
    let dir = test_base_dir().join("projects").join(raw);
    std::fs::create_dir_all(&dir).expect("create project dir");
    ProjectId::from_root(&dir, &test_paths()).expect("ProjectId")
}

fn wid(raw: &str) -> WorktreeId {
    let dir = test_base_dir().join("worktrees").join(raw);
    std::fs::create_dir_all(&dir).expect("create worktree dir");
    WorktreeId::from_root(&dir, &test_paths()).expect("WorktreeId")
}

fn rects_overlap(a: kova_ui::dock::LayoutRect, b: kova_ui::dock::LayoutRect) -> bool {
    let eps = 0.5;
    a.x + a.width - eps > b.x
        && b.x + b.width - eps > a.x
        && a.y + a.height - eps > b.y
        && b.y + b.height - eps > a.y
}

fn assert_layout_geometry_valid(
    label: &str,
    viewport_w: f32,
    viewport_h: f32,
    layout: &DockLayoutState,
    density: LayoutDensity,
) {
    let splits = SplitTree::new(PaneId(1));
    let rects = compute_region_rects(viewport_w, viewport_h, layout, &splits, density, true);
    assert!(
        !rects.is_empty(),
        "{label}: compute_region_rects returned no regions"
    );

    let expected_top = WORKTREE_BAR_HEIGHT_PX;
    let max_bottom = viewport_h - STATUSBAR_HEIGHT_PX + 1.0;

    for (region, rect) in &rects {
        assert!(
            rect.width > 0.0 && rect.height > 0.0,
            "{label}: region {region:?} has non-positive size {rect:?}"
        );
        assert!(
            rect.x >= LEFT_STRIPE_WIDTH_PX - 1.0,
            "{label}: region {region:?} intrudes into 48px Project Rail (x={})",
            rect.x
        );
        assert!(
            rect.x + rect.width <= viewport_w + 1.0,
            "{label}: region {region:?} overflows right edge ({} > {viewport_w})",
            rect.x + rect.width
        );
        assert!(
            rect.y >= expected_top - 1.0,
            "{label}: region {region:?} intrudes into titlebar/worktree top bar (y={})",
            rect.y
        );
        assert!(
            rect.y + rect.height <= max_bottom,
            "{label}: region {region:?} intrudes into 26px status bar ({} > {max_bottom})",
            rect.y + rect.height
        );
    }

    for (i, (r_a, rect_a)) in rects.iter().enumerate() {
        for (r_b, rect_b) in rects.iter().skip(i + 1) {
            assert!(
                !rects_overlap(*rect_a, *rect_b),
                "{label}: regions {r_a:?} ({rect_a:?}) and {r_b:?} ({rect_b:?}) overlap"
            );
        }
    }
}

#[test]
fn ui_smoke_small_and_large_windows_verify_layout_tokens_and_startup_defaults() {
    // Fixed shell chrome dimensions (AC 2): single unified 44px top context bar.
    assert!((TITLEBAR_HEIGHT_PX - 44.0).abs() < f32::EPSILON);
    assert!((WORKTREE_BAR_HEIGHT_PX - 44.0).abs() < f32::EPSILON);
    assert!((STATUSBAR_HEIGHT_PX - 26.0).abs() < f32::EPSILON);
    assert!((PROJECT_RAIL_WIDTH_PX - 64.0).abs() < f32::EPSILON);
    assert!((LEFT_STRIPE_WIDTH_PX - 64.0).abs() < f32::EPSILON);
    assert!((RIGHT_STRIPE_WIDTH_PX - 0.0).abs() < f32::EPSILON);

    // Startup default: bottom drawer MUST be closed, Files left panel open, right dock closed.
    let startup_layout = DockLayoutState::default();
    assert_eq!(startup_layout.bottom_open, None);
    assert_eq!(startup_layout.left_open, Some(DockToolId::Project));
    assert_eq!(startup_layout.right_open, None);

    let viewports = [
        ("small-1024x680", 1024.0_f32, 680.0_f32),
        ("small-1280x720", 1280.0_f32, 720.0_f32),
        ("large-1440x900", 1440.0_f32, 900.0_f32),
        ("large-1920x1080", 1920.0_f32, 1080.0_f32),
        ("large-2560x1440", 2560.0_f32, 1440.0_f32),
    ];

    for (name, w, h) in viewports {
        for density in [LayoutDensity::Islands, LayoutDensity::Tiling] {
            let label = format!("{name}/{density:?}/startup");
            assert_layout_geometry_valid(&label, w, h, &startup_layout, density);

            // Confirm no BottomPanel rect exists at startup.
            let splits = SplitTree::new(PaneId(1));
            let startup_rects = compute_region_rects(w, h, &startup_layout, &splits, density, true);
            assert!(
                !startup_rects
                    .iter()
                    .any(|(r, _)| *r == FocusedRegion::BottomPanel),
                "{label}: bottom drawer must be closed at startup"
            );

            // Open DB on left + right dock + Run bottom drawer: still valid & non-overlapping.
            let mut active_layout = startup_layout.clone();
            active_layout.toggle_left_mode(LeftPanelMode::Database, PaneId(1));
            assert_eq!(active_layout.left_open, Some(DockToolId::Database));
            active_layout.toggle_tool(DockToolId::Run, PaneId(1));
            assert_eq!(
                active_layout.left_open,
                Some(DockToolId::Database),
                "opening bottom drawer must preserve left_open"
            );
            assert_eq!(active_layout.bottom_open, Some(DockToolId::Run));
            active_layout.toggle_tool(DockToolId::Structure, PaneId(1));

            let full_label = format!("{name}/{density:?}/db+right+bottom");
            assert_layout_geometry_valid(&full_label, w, h, &active_layout, density);
        }
    }

    // Verify Dark and Light Aether theme tokens & non-alarming cool worktree accents.
    let dark = KovaTheme::islands_dark();
    let light = KovaTheme::from_aether(Arc::new(AetherTheme::builtin(BuiltinTheme::KovaLight)), 1);

    for theme in [&dark, &light] {
        assert_ne!(theme.surfaces().canvas, theme.surfaces().island);
        assert_ne!(theme.text().primary, theme.text().muted);
        assert_ne!(
            theme.status().ready_running_connected_add,
            theme.status().error_breakpoint_destruction_prod
        );
        // Verify HSLA conversion for primary chrome tokens produces opaque visible colors.
        assert!(hsla_from_rgba(theme.text().primary).a > 0.9);
        assert!(hsla_from_rgba(theme.borders().focus).a > 0.5);

        // Worktree accent slots use cool non-alarming colors (never matching error red).
        let wt_tokens = theme.worktree();
        let err_color = theme.status().error_breakpoint_destruction_prod;
        for color in [
            wt_tokens.main,
            wt_tokens.wt1,
            wt_tokens.wt2,
            wt_tokens.wt3,
            wt_tokens.wt4,
        ] {
            assert_ne!(color, err_color, "worktree accent must not use error red");
        }
    }
}

#[test]
fn single_row_worktree_top_bar_never_wraps_in_small_or_large_windows() {
    let make_item = |idx: usize, is_main: bool| WorktreeBarItem {
        project_id: pid("proj-smoke"),
        worktree_id: wid(&format!("wt-{idx}")),
        is_main_base: is_main,
        accent: if is_main {
            WorktreeAccentSlot::Main
        } else {
            WorktreeAccentSlot::Wt1
        },
        branch: if is_main {
            "main".to_owned()
        } else {
            format!("feat/KOVA-116-task-{idx}")
        },
        agent_glyph: "◈",
        status: if is_main {
            WorktreeAgentStatus::Idle
        } else {
            WorktreeAgentStatus::Working
        },
        changed_count: idx,
        is_dirty: idx > 0,
        is_locked: false,
        has_running_agent: !is_main,
        root_path: Some(PathBuf::from(format!("/work/proj-smoke/wt-{idx}"))),
        dirty_preview: Vec::new(),
    };

    for viewport_w in [1024.0_f32, 1280.0_f32, 1920.0_f32] {
        for count in [1usize, 4, 12] {
            let mut model = WorktreeTopBarModel::new();
            let mut items = vec![make_item(0, true)];
            for i in 1..count {
                items.push(make_item(i, false));
            }
            assert!(model.apply_snapshot(WorktreeBarSnapshot {
                project_id: pid("proj-smoke"),
                active_worktree_id: wid("wt-0"),
                items,
            }));

            let metrics = model.layout_metrics(viewport_w);
            assert!((metrics.height_px - 44.0).abs() < f32::EPSILON);
            assert_eq!(
                metrics.row_count, 1,
                "worktree bar wrapped at width={viewport_w}, count={count}"
            );
            assert!(model.items()[0].is_main_base);
        }
    }
}

#[test]
fn mini_herdr_forbids_run_test_debug_and_global_chat_outside_worktree() {
    let mut panel = MiniHerdrPanelModel::new();
    assert!(panel.active_state().is_none());
    assert!(panel.launch_item(MiniHerdrLaunchItem::Claude).is_none());
    assert!(panel.submit_composer().is_none());

    let launch_labels: Vec<&str> = MiniHerdrLaunchItem::ALL.iter().map(|i| i.label()).collect();
    assert_eq!(launch_labels, vec!["Claude", "Codex", "Gemini", "Shell"]);
    for forbidden in ["Run", "Test", "Debug", "Gradle", "Maven"] {
        assert!(
            !launch_labels.contains(&forbidden),
            "Mini-Herdr launch menu must never expose {forbidden}"
        );
    }

    let tab_labels: Vec<&str> = MiniHerdrTabKind::ALL.iter().map(|t| t.label()).collect();
    assert_eq!(tab_labels, vec!["Agent", "Shell"]);
}

#[test]
fn max_one_db_tree_and_no_fifth_db_column_guardrail() {
    // Database lives strictly in Left dock; right stripe is completely removed.
    assert_eq!(DockToolId::Database.side(), DockSide::Left);
    assert_eq!(RIGHT_STRIPE_TOP_TOOLS.as_slice(), []);
    assert_eq!(RIGHT_STRIPE_BOTTOM_TOOLS.as_slice(), []);
    assert!((RIGHT_STRIPE_WIDTH_PX - 0.0).abs() < f32::EPSILON);

    // Project Rail bottom modes have exactly Files, Git, DB — no duplicate DB entry.
    let modes = ProjectRailModel::bottom_modes();
    assert_eq!(
        modes,
        &[
            LeftPanelMode::Files,
            LeftPanelMode::Git,
            LeftPanelMode::Database,
        ]
    );
    let db_mode_count = modes
        .iter()
        .filter(|m| **m == LeftPanelMode::Database)
        .count();
    assert_eq!(db_mode_count, 1, "at most one DB tree mode is allowed");

    // Toggling Database replaces Files/Git in left_open and never opens a right/fifth DB column.
    let mut layout = DockLayoutState::default();
    let pane = PaneId(1);
    layout.toggle_tool(DockToolId::Database, pane);
    assert_eq!(layout.left_open, Some(DockToolId::Database));
    assert_eq!(layout.right_open, None);

    // Even with Left (DB) + Center (Editor) + Right (Structure) + Bottom (DatabaseResults),
    // horizontal columns are strictly <= 3 content columns (+ 1 fixed 48px Project Rail = 4 total).
    layout.toggle_tool(DockToolId::Structure, pane);
    layout.toggle_tool(DockToolId::DatabaseResults, pane);
    let splits = SplitTree::new(pane);
    let rects = compute_region_rects(
        1440.0,
        900.0,
        &layout,
        &splits,
        LayoutDensity::Islands,
        true,
    );

    let horizontal_columns: Vec<_> = rects
        .iter()
        .filter(|(r, _)| *r != FocusedRegion::BottomPanel)
        .collect();
    assert_eq!(
        horizontal_columns.len(),
        3,
        "left + center + right = 3 content columns (+ 48px Project Rail = 4 total, never a 5th DB column)"
    );
    let left_dock_count = rects
        .iter()
        .filter(|(r, _)| *r == FocusedRegion::ProjectDock)
        .count();
    assert_eq!(left_dock_count, 1);
}

#[test]
fn shortcuts_guardrail_zero_duplicates_and_contextual_routing_on_mac_and_linux() {
    let now = Instant::now();

    for (
        platform,
        palette,
        commit,
        find_or_handoff,
        files,
        git,
        db,
        run,
        debug,
        blocked,
        new_task,
    ) in [
        (
            Platform::MacOs,
            "cmd-k",
            "cmd-shift-k",
            "cmd-shift-f",
            "cmd-1",
            "cmd-9",
            "cmd-6",
            "cmd-4",
            "cmd-5",
            "cmd-j",
            "cmd-n",
        ),
        (
            Platform::Linux,
            "ctrl-k",
            "ctrl-shift-k",
            "ctrl-shift-f",
            "alt-1",
            "alt-9",
            "alt-6",
            "alt-4",
            "alt-5",
            "ctrl-j",
            "ctrl-n",
        ),
    ] {
        // Zero duplicate effective shortcuts in menu key bindings and preset layer rules.
        let mut seen_menu: BTreeMap<String, String> = BTreeMap::new();
        for binding in menu_key_bindings(platform) {
            let key = binding
                .keystrokes()
                .iter()
                .map(gpui::KeybindingKeystroke::unparse)
                .collect::<Vec<_>>()
                .join(" ");
            let action = binding.action().name().to_owned();
            if let Some(prev) = seen_menu.insert(key.clone(), action.clone()) {
                panic!("duplicate menu shortcut `{key}` on {platform:?}: `{prev}` vs `{action}`");
            }
        }

        let keymap = jetbrains_keymap_layer_ref(platform);
        let mut seen_rules: BTreeMap<(Option<FocusContext>, Option<String>, String), String> =
            BTreeMap::new();
        for rule in &keymap.rules {
            let key = (
                rule.root_context,
                rule.when.as_ref().map(|w| format!("{w:?}")),
                format!("{:?}", rule.chord),
            );
            let target = format!("{:?}", rule.target);
            if let Some(prev) = seen_rules.insert(key.clone(), target.clone()) {
                panic!(
                    "duplicate effective preset shortcut on {platform:?} for {key:?}: `{prev}` vs `{target}`"
                );
            }
        }

        let mut layer = KeyDispatchLayer::new(platform);
        let editor_ctx = DispatchContext {
            leaf: FocusContext::EditorText,
            vim_enabled: false,
            editor_read_only: false,
            sql_console_active: false,
            diff_viewer_active: false,
        };
        let tool_ctx = DispatchContext {
            leaf: FocusContext::ToolWindow,
            ..editor_ctx
        };
        let dispatch =
            |layer: &mut KeyDispatchLayer, key: &str, ctx: DispatchContext, eligible: bool| {
                let ks = gpui::Keystroke::parse(key).expect("valid keystroke");
                let stroke = shortcut_stroke(&ks).expect("mappable keystroke");
                layer.dispatch_with_run_debug_context(stroke, ctx, eligible, now)
            };

        assert_eq!(
            dispatch(&mut layer, palette, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::OpenCommandPalette)
        );
        assert_eq!(
            dispatch(&mut layer, commit, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::ToggleCommitPanel)
        );
        assert_eq!(
            dispatch(&mut layer, find_or_handoff, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::FindInFiles)
        );
        assert_eq!(
            dispatch(&mut layer, find_or_handoff, tool_ctx, true),
            DispatchOutcome::Action(ShellAction::HandoffToAgent)
        );
        assert_eq!(
            dispatch(&mut layer, files, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Project))
        );
        assert_eq!(
            dispatch(&mut layer, git, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Commit))
        );
        assert_eq!(
            dispatch(&mut layer, db, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Database))
        );
        assert_eq!(
            dispatch(&mut layer, run, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Run))
        );
        assert_eq!(
            dispatch(&mut layer, debug, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Debug))
        );
        assert_eq!(
            dispatch(&mut layer, blocked, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::OpenBlockedQueue)
        );
        assert_eq!(
            dispatch(&mut layer, new_task, editor_ctx, false),
            DispatchOutcome::Action(ShellAction::NewTaskWorktree)
        );

        // Double-Shift still opens Search Everywhere (`SearchScope::All`).
        let shift_on = gpui::Modifiers {
            shift: true,
            ..gpui::Modifiers::default()
        };
        let shift_off = gpui::Modifiers::default();
        assert_eq!(
            layer.dispatch_modifiers_changed(shift_on, false, editor_ctx, now),
            DispatchOutcome::Unhandled
        );
        assert_eq!(
            layer.dispatch_modifiers_changed(
                shift_off,
                false,
                editor_ctx,
                now + Duration::from_millis(30)
            ),
            DispatchOutcome::Unhandled
        );
        assert_eq!(
            layer.dispatch_modifiers_changed(
                shift_on,
                false,
                editor_ctx,
                now + Duration::from_millis(90)
            ),
            DispatchOutcome::Unhandled
        );
        assert_eq!(
            layer.dispatch_modifiers_changed(
                shift_off,
                false,
                editor_ctx,
                now + Duration::from_millis(130)
            ),
            DispatchOutcome::Action(ShellAction::OpenSearchEverywhere)
        );
    }
}

#[test]
fn no_duplicate_tabs_within_worktree_for_files_and_sql_consoles() {
    let base = test_base_dir().join("tab-dedup");
    let first_root = base.join("wt-a");
    let second_root = base.join("wt-b");
    std::fs::create_dir_all(first_root.join("src")).expect("first dir");
    std::fs::create_dir_all(second_root.join("src")).expect("second dir");
    let paths = test_paths();

    let mut contexts = WorkspaceContexts::default();
    let project_id = contexts.open_project(&first_root, &paths).expect("open");
    let first_wt_id = contexts.projects[&project_id]
        .main_worktree_id()
        .expect("main wt");
    let second_wt_id = contexts
        .register_worktree(&project_id, &second_root, &paths)
        .expect("wt b");

    let active_a: ActiveWorkspaceContext = contexts
        .activate(&paths, &project_id, &first_wt_id)
        .expect("activate A")
        .clone();
    let active_b: ActiveWorkspaceContext = contexts
        .activate(&paths, &project_id, &second_wt_id)
        .expect("activate B")
        .clone();

    let mut manager = WorktreeEditorManager::new();
    manager.activate_worktree(&active_a);

    let first_id = manager
        .open_file("src/main.rs", "main.rs", "Rust")
        .expect("open file 1");
    let second_id = manager
        .open_file("src/main.rs", "main.rs", "Rust")
        .expect("re-open file 1");
    assert_eq!(first_id, second_id, "re-opening same file must reuse tab");
    assert_eq!(
        manager
            .active_state()
            .and_then(|s| s.active_tabs())
            .map(TabGroupModel::tab_count),
        Some(1)
    );

    let sql_1 = manager
        .open_sql_tab("kova-sql://wt-a/console-1.sql", "orders.sql")
        .expect("open sql 1");
    let sql_2 = manager
        .open_sql_tab("kova-sql://wt-a/console-1.sql", "orders.sql")
        .expect("re-open sql 1");
    assert_eq!(sql_1, sql_2, "re-opening same SQL console must reuse tab");
    assert_eq!(
        manager
            .active_state()
            .and_then(|s| s.active_tabs())
            .map(TabGroupModel::tab_count),
        Some(2)
    );

    // Switching to worktree B starts with an isolated tab strip (no leak from A).
    manager.activate_worktree(&active_b);
    assert_eq!(
        manager
            .active_state()
            .and_then(|s| s.active_tabs())
            .map(TabGroupModel::tab_count),
        Some(0)
    );
    let _b_id = manager
        .open_file("src/main.rs", "main.rs", "Rust")
        .expect("open file in B");
    assert_eq!(
        manager
            .active_state()
            .and_then(|s| s.active_tabs())
            .map(TabGroupModel::tab_count),
        Some(1)
    );

    // Returning to A restores both tabs with zero duplicates.
    manager.activate_worktree(&active_a);
    assert_eq!(
        manager
            .active_state()
            .and_then(|s| s.active_tabs())
            .map(TabGroupModel::tab_count),
        Some(2)
    );
}
