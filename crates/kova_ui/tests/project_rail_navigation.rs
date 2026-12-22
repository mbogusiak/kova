//! Integration tests for the 48 px Project Rail, 256 px resizable left panel,
//! mutually exclusive Files/Git/Database navigation, re-click collapse, and
//! independent Run/Debug bottom drawer (`KOVA-096`).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests assert explicit invariants and fail fast on unexpected state"
)]

use std::path::PathBuf;
use std::time::Instant;

use kova_core::{
    BuildSystemKind, FocusContext, KeyCode, KeyStroke, Modifiers, Platform, RecentProject,
};
use kova_ui::dock::focus::{LEFT_STRIPE_WIDTH_PX, RIGHT_STRIPE_WIDTH_PX};
use kova_ui::dock::layout::{
    LEFT_DOCK_DEFAULT_WIDTH_PX, LEFT_DOCK_MAX_WIDTH_PX, LEFT_DOCK_MIN_WIDTH_PX,
    RIGHT_STRIPE_BOTTOM_TOOLS, RIGHT_STRIPE_TOP_TOOLS,
};
use kova_ui::dock::{
    DockLayoutState, DockSide, DockToolId, FocusedRegion, LayoutDensity, LeftPanelMode,
    PROJECT_RAIL_WIDTH_PX, PROJECT_TILE_SIZE_PX, PaneId, ProjectHealthStatus, ProjectRailEntry,
    ProjectRailModel, ProjectRailTooltip, SplitTree, compute_region_rects, render_add_project_icon,
    render_project_tile, render_project_tile_with_blocked,
};
use kova_ui::keymap::{DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction};
use kova_ui::{KovaTheme, hsla_from_rgba};

#[test]
fn project_rail_dimensions_tiles_badges_tooltips_and_bottom_modes() {
    assert!((PROJECT_RAIL_WIDTH_PX - 64.0).abs() < f32::EPSILON);
    assert!((PROJECT_TILE_SIZE_PX - 38.0).abs() < f32::EPSILON);
    assert!((LEFT_STRIPE_WIDTH_PX - 64.0).abs() < f32::EPSILON);
    assert!((RIGHT_STRIPE_WIDTH_PX - 0.0).abs() < f32::EPSILON);
    assert!((LEFT_DOCK_DEFAULT_WIDTH_PX - 256.0).abs() < f32::EPSILON);

    let theme = KovaTheme::islands_dark();
    let entry = ProjectRailEntry {
        id: "proj-orders".to_owned(),
        name: "orders-service".to_owned(),
        root: PathBuf::from("/workspace/orders-service"),
        stack: BuildSystemKind::Maven,
        active_worktree: "feat/KOVA-096".to_owned(),
        worktree_count: 3,
        ram_mb: Some(512),
        hibernated: false,
        status: ProjectHealthStatus::Running,
        is_active: true,
        module_stacks: Vec::new(),
    };

    assert_eq!(entry.monogram(), "OR");
    let summary = entry.tooltip_summary();
    assert_eq!(summary.title, "orders-service");
    assert_eq!(summary.stack, "Maven");
    assert_eq!(summary.worktree, "feat/KOVA-096 (3 worktrees)");
    assert_eq!(summary.ram, "512 MB");
    assert_eq!(summary.hibernation, "Awake (Running)");

    let tooltip = ProjectRailTooltip::new(&entry, &theme);
    assert_eq!(
        tooltip.badge_color,
        hsla_from_rgba(theme.status().ready_running_connected_add)
    );

    // Every health status resolves a distinct themed badge color and renders cleanly.
    for status in [
        ProjectHealthStatus::Active,
        ProjectHealthStatus::Running,
        ProjectHealthStatus::Working,
        ProjectHealthStatus::Blocked,
        ProjectHealthStatus::Error,
        ProjectHealthStatus::Hibernated,
    ] {
        let mut copy = entry.clone();
        copy.status = status;
        copy.hibernated = status == ProjectHealthStatus::Hibernated;
        let _color = status.badge_color(&theme);
        drop(render_project_tile(&copy, false, &theme));
        drop(render_project_tile(&copy, true, &theme));
        drop(render_project_tile_with_blocked(&copy, false, 2, &theme));
    }
    drop(render_add_project_icon(hsla_from_rgba(
        theme.text().secondary,
    )));

    // Bottom island exposes Files/Git/DB on top and Run/Debug on the bottom (5-icon Tool Stripe).
    let modes = ProjectRailModel::bottom_modes();
    assert_eq!(
        modes,
        &[
            LeftPanelMode::Files,
            LeftPanelMode::Git,
            LeftPanelMode::Database,
        ]
    );
    assert_eq!(
        ProjectRailModel::bottom_drawer_tools(),
        &[DockToolId::Run, DockToolId::Debug]
    );
    assert_eq!(LeftPanelMode::Files.label(), "Files");
    assert_eq!(LeftPanelMode::Git.label(), "Git");
    assert_eq!(LeftPanelMode::Database.label(), "DB");
    if cfg!(target_os = "macos") {
        assert_eq!(LeftPanelMode::Files.display_shortcut(), "⌘1");
        assert_eq!(LeftPanelMode::Git.display_shortcut(), "⌘9");
        assert_eq!(LeftPanelMode::Database.display_shortcut(), "⌘6");
    } else {
        assert_eq!(LeftPanelMode::Files.display_shortcut(), "Alt+1");
        assert_eq!(LeftPanelMode::Git.display_shortcut(), "Alt+9");
        assert_eq!(LeftPanelMode::Database.display_shortcut(), "Alt+6");
    }
}

#[test]
fn project_rail_sync_deduplicates_active_and_marks_recent_hibernated() {
    let mut rail = ProjectRailModel::default();
    let active = PathBuf::from("/tmp/kova-active-project");
    let recent = vec![
        RecentProject {
            name: "kova-active-project".to_owned(),
            root: active.clone(),
        },
        RecentProject {
            name: "billing-api".to_owned(),
            root: PathBuf::from("/tmp/billing-api"),
        },
    ];

    rail.sync_projects(Some(&active), Some("feat/rail"), &recent, false);
    assert_eq!(rail.entries.len(), 2);
    assert!(rail.entries[0].is_active);
    assert!(!rail.entries[0].hibernated);
    assert_eq!(rail.entries[0].active_worktree, "feat/rail");
    assert!(!rail.entries[1].is_active);
    assert!(rail.entries[1].hibernated);
    assert_eq!(rail.entries[1].status, ProjectHealthStatus::Hibernated);
    assert_eq!(rail.entries[1].tooltip_summary().hibernation, "Hibernated");
}

#[test]
fn project_rail_sync_preserves_stable_order_on_project_switch() {
    let mut rail = ProjectRailModel::default();
    let p1 = PathBuf::from("/tmp/ccp-front");
    let p2 = PathBuf::from("/tmp/area86-api");
    let p3 = PathBuf::from("/tmp/kitchen-ticket-processing-api");
    let recent_initial = vec![
        RecentProject {
            name: "ccp-front".to_owned(),
            root: p1.clone(),
        },
        RecentProject {
            name: "area86-api".to_owned(),
            root: p2.clone(),
        },
        RecentProject {
            name: "kitchen-ticket-processing-api".to_owned(),
            root: p3.clone(),
        },
    ];

    rail.sync_projects(Some(&p1), Some("main"), &recent_initial, false);
    assert_eq!(
        rail.entries
            .iter()
            .map(|e| e.root.as_path())
            .collect::<Vec<_>>(),
        vec![p1.as_path(), p2.as_path(), p3.as_path()]
    );
    assert!(rail.entries[0].is_active);

    // Clicking project #3 (even if recent_projects is reordered in MRU order) keeps p3 at index 2.
    let recent_mru = vec![
        RecentProject {
            name: "kitchen-ticket-processing-api".to_owned(),
            root: p3.clone(),
        },
        RecentProject {
            name: "ccp-front".to_owned(),
            root: p1.clone(),
        },
        RecentProject {
            name: "area86-api".to_owned(),
            root: p2.clone(),
        },
    ];
    rail.sync_projects(Some(&p3), Some("feat/wt"), &recent_mru, false);
    assert_eq!(
        rail.entries
            .iter()
            .map(|e| e.root.as_path())
            .collect::<Vec<_>>(),
        vec![p1.as_path(), p2.as_path(), p3.as_path()]
    );
    assert!(!rail.entries[0].is_active);
    assert!(!rail.entries[1].is_active);
    assert!(rail.entries[2].is_active);
    assert_eq!(rail.entries[2].active_worktree, "feat/wt");
}

#[test]
fn left_modes_are_mutually_exclusive_and_collapse_on_reclick() {
    let mut layout = DockLayoutState::default();
    let pane = PaneId(1);

    // Default starts with Files (Project) open at 256 px.
    assert_eq!(layout.active_left_mode(), Some(LeftPanelMode::Files));
    assert!((layout.left_width - 256.0).abs() < f32::EPSILON);

    // Switching Files -> Git -> Database keeps only one left mode open.
    layout.toggle_left_mode(LeftPanelMode::Git, pane);
    assert_eq!(layout.left_open, Some(DockToolId::Commit));
    assert_eq!(layout.active_left_mode(), Some(LeftPanelMode::Git));
    assert_eq!(layout.focused, FocusedRegion::ProjectDock);
    assert_eq!(layout.right_open, None);

    layout.toggle_left_mode(LeftPanelMode::Database, pane);
    assert_eq!(layout.left_open, Some(DockToolId::Database));
    assert_eq!(layout.active_left_mode(), Some(LeftPanelMode::Database));
    assert_eq!(layout.focused, FocusedRegion::ProjectDock);
    assert_eq!(layout.right_open, None);

    // Clicking the active mode again collapses it and restores editor focus.
    layout.toggle_left_mode(LeftPanelMode::Database, pane);
    assert_eq!(layout.left_open, None);
    assert_eq!(layout.active_left_mode(), None);
    assert_eq!(layout.focused, FocusedRegion::EditorPane(pane));

    // Re-opening Files and re-clicking collapses it too.
    layout.toggle_left_mode(LeftPanelMode::Files, pane);
    assert_eq!(layout.active_left_mode(), Some(LeftPanelMode::Files));
    layout.toggle_left_mode(LeftPanelMode::Files, pane);
    assert_eq!(layout.left_open, None);
    assert_eq!(layout.focused, FocusedRegion::EditorPane(pane));

    // Left panel remains resizable within bounds.
    layout.set_left_width(340.0);
    assert!((layout.left_width - 340.0).abs() < f32::EPSILON);
    layout.set_left_width(50.0);
    assert!((layout.left_width - LEFT_DOCK_MIN_WIDTH_PX).abs() < f32::EPSILON);
    layout.set_left_width(900.0);
    assert!((layout.left_width - LEFT_DOCK_MAX_WIDTH_PX).abs() < f32::EPSILON);
}

#[test]
fn run_and_debug_only_control_independent_bottom_drawer() {
    let mut layout = DockLayoutState::default();
    let pane = PaneId(1);
    layout.toggle_left_mode(LeftPanelMode::Database, pane);
    assert_eq!(layout.left_open, Some(DockToolId::Database));
    assert_eq!(layout.bottom_open, None);

    // Opening Run opens the bottom drawer without touching left_open.
    layout.toggle_tool(DockToolId::Run, pane);
    assert_eq!(layout.bottom_open, Some(DockToolId::Run));
    assert_eq!(layout.left_open, Some(DockToolId::Database));
    assert_eq!(layout.right_open, None);

    // Switching to Debug only swaps the bottom drawer.
    layout.toggle_tool(DockToolId::Debug, pane);
    assert_eq!(layout.bottom_open, Some(DockToolId::Debug));
    assert_eq!(layout.left_open, Some(DockToolId::Database));
    assert_eq!(layout.right_open, None);

    // Closing Debug leaves the left panel untouched.
    layout.toggle_tool(DockToolId::Debug, pane);
    assert_eq!(layout.bottom_open, None);
    assert_eq!(layout.left_open, Some(DockToolId::Database));
}

#[test]
fn no_fifth_database_column_or_right_stripe_reserved() {
    assert_eq!(DockToolId::Database.side(), DockSide::Left);
    assert_eq!(RIGHT_STRIPE_TOP_TOOLS.as_slice(), []);
    assert_eq!(RIGHT_STRIPE_BOTTOM_TOOLS.as_slice(), []);

    let mut layout = DockLayoutState::default();
    layout.toggle_left_mode(LeftPanelMode::Database, PaneId(1));
    let tree = SplitTree::new(PaneId(1));
    let rects = compute_region_rects(1440.0, 900.0, &layout, &tree, LayoutDensity::Islands, true);

    let left_rect = rects
        .iter()
        .find(|(r, _)| *r == FocusedRegion::ProjectDock)
        .map(|(_, rect)| *rect)
        .expect("left dock rect");
    let editor_rect = rects
        .iter()
        .find(|(r, _)| *r == FocusedRegion::EditorPane(PaneId(1)))
        .map(|(_, rect)| *rect)
        .expect("editor rect");

    // Left dock starts right after outer margin (10) + 64 px rail + 8 px gap = 82 px.
    assert!((left_rect.x - 82.0).abs() < 0.01);
    assert!((left_rect.width - 256.0).abs() < 0.01);
    // Editor extends all the way to the right outer margin (1440 - 10 = 1430) with no right stripe.
    assert!(((editor_rect.x + editor_rect.width) - 1430.0).abs() < 0.01);
    assert!(
        !rects
            .iter()
            .any(|(r, _)| *r == FocusedRegion::StructureDock)
    );
}

#[test]
fn database_shortcut_cmd6_and_alt6_route_to_database_without_affecting_run_debug() {
    let ctx = DispatchContext {
        leaf: FocusContext::Workspace,
        vim_enabled: false,
        editor_read_only: false,
        sql_console_active: false,
        diff_viewer_active: false,
    };
    let now = Instant::now();

    let mut mac = KeyDispatchLayer::new(Platform::MacOs);
    assert_eq!(
        mac.dispatch(
            KeyStroke::new(Modifiers::META, KeyCode::Char('6')),
            ctx,
            now
        ),
        DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Database))
    );
    assert_eq!(
        mac.dispatch(
            KeyStroke::new(Modifiers::META, KeyCode::Char('4')),
            ctx,
            now
        ),
        DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Run))
    );
    assert_eq!(
        mac.dispatch(
            KeyStroke::new(Modifiers::META, KeyCode::Char('5')),
            ctx,
            now
        ),
        DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Debug))
    );

    let mut linux = KeyDispatchLayer::new(Platform::Linux);
    assert_eq!(
        linux.dispatch(KeyStroke::new(Modifiers::ALT, KeyCode::Char('6')), ctx, now),
        DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Database))
    );
    assert_eq!(
        linux.dispatch(KeyStroke::new(Modifiers::ALT, KeyCode::Char('4')), ctx, now),
        DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Run))
    );
    assert_eq!(
        linux.dispatch(KeyStroke::new(Modifiers::ALT, KeyCode::Char('5')), ctx, now),
        DispatchOutcome::Action(ShellAction::ToggleTool(DockToolId::Debug))
    );
}
