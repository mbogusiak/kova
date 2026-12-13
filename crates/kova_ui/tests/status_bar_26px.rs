//! Headless UI/model tests for the 26 px single-row status bar (`KOVA-113`):
//! - 26 px height and full indicator set (physical worktree path, `Pull main`, confirmed port,
//!   real LSP lifecycle state, RAM / sleeping-project count, `config.toml` action),
//! - atomic `(ProjectId, WorktreeId)` switching with stale-update rejection,
//! - strict separation of file-save `Ready` from real LSP `Ready` and distinct missing LSP/port
//!   states,
//! - active / hibernated / error project lifecycle coverage and non-alarming cool worktree colors.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests abort with clear failure context"
)]

use std::path::PathBuf;
use std::sync::OnceLock;

use kova_config::KovaPaths;
use kova_core::{
    ListeningEndpoint, PortLifecycleState, ProjectId, WorktreeContextKey, WorktreeId,
    WorktreePortBadge,
};
use kova_theme::{RgbaColor, StatusTokens, WorktreeTokens};
use kova_ui::dock::{DockLayoutState, LayoutDensity, PaneId, SplitTree, compute_region_rects};
use kova_ui::{
    BadgeVariant, LspStatusIndicator, LspStatusState, ProjectHealthStatus, PullMainState,
    STATUSBAR_HEIGHT_PX, StatusBarContextSnapshot, StatusBarPortState, StatusBarState,
    WorktreeAccentSlot,
};

fn test_base_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join("kova-113-status-bar-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    })
}

fn test_paths() -> KovaPaths {
    let base = test_base_dir();
    KovaPaths::from_roots(base.join("config"), base.join("data"), base.join("cache")).unwrap()
}

fn pid(raw: &str) -> ProjectId {
    let dir = test_base_dir().join("projects").join(raw);
    std::fs::create_dir_all(&dir).unwrap();
    ProjectId::from_root(&dir, &test_paths()).unwrap()
}

fn wid(raw: &str) -> WorktreeId {
    let dir = test_base_dir().join("worktrees").join(raw);
    std::fs::create_dir_all(&dir).unwrap();
    WorktreeId::from_root(&dir, &test_paths()).unwrap()
}

fn ctx_key(project: &str, worktree: &str) -> WorktreeContextKey {
    WorktreeContextKey::new(pid(project), wid(worktree))
}

fn listening_badge(worktree: &str, port: u16, configured_port: Option<u16>) -> WorktreePortBadge {
    WorktreePortBadge {
        worktree_id: wid(worktree),
        run_id: 42,
        service_label: "API".to_owned(),
        configured_offset: 100,
        configured_port,
        active_port: Some(port),
        open_url: Some(format!("http://127.0.0.1:{port}/")),
        state: PortLifecycleState::Listening {
            endpoint: ListeningEndpoint {
                scheme: "http".to_owned(),
                host: "127.0.0.1".to_owned(),
                port,
                path: "/".to_owned(),
            },
        },
    }
}

fn reserved_badge(worktree: &str, configured_port: Option<u16>, offset: u16) -> WorktreePortBadge {
    WorktreePortBadge {
        worktree_id: wid(worktree),
        run_id: 43,
        service_label: "API".to_owned(),
        configured_offset: offset,
        configured_port,
        active_port: None,
        open_url: None,
        state: PortLifecycleState::Reserved,
    }
}

fn exited_badge(worktree: &str, exit_code: Option<i32>) -> WorktreePortBadge {
    WorktreePortBadge {
        worktree_id: wid(worktree),
        run_id: 44,
        service_label: "API".to_owned(),
        configured_offset: 100,
        configured_port: Some(8180),
        active_port: None,
        open_url: None,
        state: PortLifecycleState::Exited { exit_code },
    }
}

#[test]
fn status_bar_height_is_26px_and_layout_reserves_single_row() {
    assert!((STATUSBAR_HEIGHT_PX - 26.0).abs() < f32::EPSILON);

    let dock = DockLayoutState::default();
    let splits = SplitTree::new(PaneId(1));
    let density = LayoutDensity::default();
    let viewport_h = 900.0;
    let rects = compute_region_rects(1440.0, viewport_h, &dock, &splits, density, true);
    let editor_rect = rects
        .iter()
        .find(|(region, _)| matches!(region, kova_ui::FocusedRegion::EditorPane(_)))
        .map(|(_, rect)| *rect)
        .expect("editor pane rect present");

    let margin = density.outer_margin_px();
    let gap = density.island_gap_px();
    let expected_bottom = viewport_h - margin - STATUSBAR_HEIGHT_PX - gap;
    assert!(
        ((editor_rect.y + editor_rect.height) - expected_bottom).abs() < 0.5,
        "editor bottom {} should align right above single 26px status bar (expected {})",
        editor_rect.y + editor_rect.height,
        expected_bottom
    );
}

#[test]
fn status_bar_displays_all_required_indicators_and_pull_main_states() {
    let ctx = ctx_key("alpha", "wt-1");
    let wt_path = PathBuf::from("/workspace/alpha-wt-1");
    let cfg_path = PathBuf::from("/Users/dev/.config/kova/config.toml");
    let badge = listening_badge("wt-1", 8180, Some(8180));

    let mut bar = StatusBarState::default();
    bar.switch_context(StatusBarContextSnapshot {
        context: ctx.clone(),
        worktree_path: wt_path.clone(),
        worktree_slot: WorktreeAccentSlot::Wt1,
        git_branch: "feat/status-bar".to_owned(),
        project_health: ProjectHealthStatus::Active,
        port_state: StatusBarPortState::from_badge(Some(&badge)),
        lsp_status: LspStatusState::ready("jdt.ls"),
        active_project_ram_mb: Some(352),
        sleeping_projects: 2,
        config_toml_path: Some(cfg_path.clone()),
    });

    assert_eq!(bar.worktree_path.as_ref(), Some(&wt_path));
    assert_eq!(
        bar.format_worktree_path().as_deref(),
        Some("/workspace/alpha-wt-1")
    );
    assert_eq!(bar.pull_main_state.button_label(), "Pull main");
    assert_eq!(bar.pull_main_state.detail_message(), None);
    assert_eq!(bar.port_state.confirmed_port(), Some(8180));
    assert_eq!(bar.port_state.open_url(), Some("http://127.0.0.1:8180/"));
    assert_eq!(bar.format_port_label(), "Port: :8180");
    assert!(bar.is_lsp_ready());
    assert_eq!(bar.format_lsp_label(), "LSP (jdt.ls): ready");
    assert_eq!(bar.format_ram_label(), "RAM 352 MB");
    assert_eq!(
        bar.format_ram_and_sleeping_label(),
        "RAM 352 MB · 2 sleeping"
    );
    assert_eq!(bar.config_toml_path.as_ref(), Some(&cfg_path));

    // Pull main lifecycle transitions for active context.
    assert!(bar.apply_pull_main_for_context(&ctx, PullMainState::Pulling));
    assert_eq!(bar.pull_main_state.button_label(), "Pulling…");
    assert_eq!(bar.pull_main_state.detail_message(), None);

    assert!(bar.apply_pull_main_for_context(
        &ctx,
        PullMainState::Succeeded("Fast-forwarded 3 commits".to_owned())
    ));
    assert_eq!(bar.pull_main_state.button_label(), "Pull main");
    assert_eq!(
        bar.pull_main_state.detail_message(),
        Some("Fast-forwarded 3 commits")
    );

    assert!(
        bar.apply_pull_main_for_context(&ctx, PullMainState::Failed("Non-fast-forward".to_owned()))
    );
    assert_eq!(bar.pull_main_state.button_label(), "Pull main");
    assert_eq!(
        bar.pull_main_state.detail_message(),
        Some("Non-fast-forward")
    );
}

#[test]
fn atomic_context_switch_leaves_zero_stale_data_and_rejects_inactive_updates() {
    let alpha_wt1 = ctx_key("proj-a", "wt-1");
    let alpha_wt2 = ctx_key("proj-a", "wt-2");
    let beta_wt1 = ctx_key("proj-b", "wt-1");

    let alpha_badge = listening_badge("wt-1", 8180, Some(8180));
    let beta_badge = listening_badge("wt-1", 9200, Some(9200));

    let mut bar = StatusBarState::default();
    bar.switch_context(StatusBarContextSnapshot {
        context: alpha_wt1.clone(),
        worktree_path: PathBuf::from("/repos/proj-a/wt-1"),
        worktree_slot: WorktreeAccentSlot::Wt1,
        git_branch: "feat/a1".to_owned(),
        project_health: ProjectHealthStatus::Active,
        port_state: StatusBarPortState::from_badge(Some(&alpha_badge)),
        lsp_status: LspStatusState::ready("jdt.ls"),
        active_project_ram_mb: Some(512),
        sleeping_projects: 1,
        config_toml_path: Some(PathBuf::from("/repos/proj-a/config.toml")),
    });
    assert!(bar.apply_pull_main_for_context(
        &alpha_wt1,
        PullMainState::Succeeded("Already up to date".to_owned())
    ));

    // Atomically switch to (proj-b, wt-1) with no port, indexing LSP, and different RAM.
    bar.switch_context(StatusBarContextSnapshot {
        context: beta_wt1.clone(),
        worktree_path: PathBuf::from("/repos/proj-b/wt-1"),
        worktree_slot: WorktreeAccentSlot::Wt2,
        git_branch: "main".to_owned(),
        project_health: ProjectHealthStatus::Working,
        port_state: StatusBarPortState::None,
        lsp_status: LspStatusState::new(LspStatusIndicator::Indexing, Some("tsserver".to_owned())),
        active_project_ram_mb: Some(96),
        sleeping_projects: 2,
        config_toml_path: Some(PathBuf::from("/repos/proj-b/config.toml")),
    });

    assert_eq!(bar.context.as_ref(), Some(&beta_wt1));
    assert_eq!(
        bar.worktree_path.as_deref(),
        Some(std::path::Path::new("/repos/proj-b/wt-1"))
    );
    assert_eq!(bar.worktree_slot, WorktreeAccentSlot::Wt2);
    assert_eq!(bar.git_branch, "main");
    assert_eq!(bar.pull_main_state, PullMainState::Idle);
    assert_eq!(bar.port_state, StatusBarPortState::None);
    assert_eq!(bar.format_port_label(), "Port: none");
    assert!(!bar.is_lsp_ready());
    assert_eq!(bar.format_lsp_label(), "LSP (tsserver): indexing");
    assert_eq!(bar.active_project_ram_mb, Some(96));
    assert_eq!(bar.sleeping_projects, 2);

    // Stale updates from old project (proj-a, wt-1) and sibling worktree (proj-a, wt-2) must be rejected.
    assert!(!bar.apply_port_badge_for_context(&alpha_wt1, Some(&alpha_badge)));
    assert!(!bar.apply_port_badge_for_context(&alpha_wt2, Some(&alpha_badge)));
    assert!(!bar.apply_lsp_status_for_context(&alpha_wt1, LspStatusState::ready("jdt.ls")));
    assert!(
        !bar.apply_pull_main_for_context(
            &alpha_wt1,
            PullMainState::Failed("stale error".to_owned())
        )
    );
    assert!(!bar.apply_project_health_and_ram_for_project(
        &alpha_wt1.project_id,
        ProjectHealthStatus::Error,
        Some(999),
        0
    ));

    // State remains untouched by stale updates.
    assert_eq!(bar.port_state, StatusBarPortState::None);
    assert_eq!(bar.format_lsp_label(), "LSP (tsserver): indexing");
    assert_eq!(bar.pull_main_state, PullMainState::Idle);
    assert_eq!(bar.project_health, ProjectHealthStatus::Working);
    assert_eq!(bar.active_project_ram_mb, Some(96));

    // Updates matching active (proj-b, wt-1) apply cleanly.
    assert!(bar.apply_port_badge_for_context(&beta_wt1, Some(&beta_badge)));
    assert_eq!(bar.port_state.confirmed_port(), Some(9200));
    assert!(bar.apply_lsp_status_for_context(&beta_wt1, LspStatusState::ready("tsserver")));
    assert!(bar.is_lsp_ready());
    assert!(bar.apply_project_health_and_ram_for_project(
        &beta_wt1.project_id,
        ProjectHealthStatus::Active,
        Some(140),
        2
    ));
    assert_eq!(bar.active_project_ram_mb, Some(140));

    // reset_for_context also atomically clears port/LSP/pull/RAM when entering a fresh context.
    bar.reset_for_context(
        alpha_wt2.clone(),
        PathBuf::from("/repos/proj-a/wt-2"),
        WorktreeAccentSlot::Wt3,
        "fix/bug".to_owned(),
    );
    assert_eq!(bar.context.as_ref(), Some(&alpha_wt2));
    assert_eq!(bar.port_state, StatusBarPortState::None);
    assert_eq!(bar.lsp_status, LspStatusState::none());
    assert_eq!(bar.pull_main_state, PullMainState::Idle);
    assert_eq!(bar.active_project_ram_mb, None);
}

#[test]
fn file_save_ready_is_never_conflated_with_lsp_ready_and_missing_states_are_distinct() {
    let mut bar = StatusBarState::default();
    assert_eq!(bar.file_save_status, "Ready");
    assert_eq!(bar.format_file_save_label(), "File: Ready");
    assert!(!bar.is_lsp_ready());
    assert_eq!(bar.format_lsp_label(), "LSP: none");
    assert_eq!(bar.lsp_status.state.badge_variant(), BadgeVariant::Muted);

    // Every non-Ready LSP lifecycle state must report is_lsp_ready() == false even when file_save_status == "Ready".
    let non_ready_cases = [
        (
            LspStatusIndicator::None,
            None,
            "LSP: none",
            BadgeVariant::Muted,
        ),
        (
            LspStatusIndicator::Stopped,
            Some("jdt.ls"),
            "LSP (jdt.ls): stopped",
            BadgeVariant::Muted,
        ),
        (
            LspStatusIndicator::Starting,
            Some("jdt.ls"),
            "LSP (jdt.ls): starting",
            BadgeVariant::Accent,
        ),
        (
            LspStatusIndicator::Initializing,
            Some("jdt.ls"),
            "LSP (jdt.ls): initializing",
            BadgeVariant::Accent,
        ),
        (
            LspStatusIndicator::Indexing,
            Some("jdt.ls"),
            "LSP (jdt.ls): indexing",
            BadgeVariant::Accent,
        ),
        (
            LspStatusIndicator::ShuttingDown,
            Some("jdt.ls"),
            "LSP (jdt.ls): stopping",
            BadgeVariant::Muted,
        ),
        (
            LspStatusIndicator::Hibernated,
            None,
            "LSP: sleeping",
            BadgeVariant::Muted,
        ),
        (
            LspStatusIndicator::Failed("crash".to_owned()),
            Some("jdt.ls"),
            "LSP (jdt.ls): error",
            BadgeVariant::Error,
        ),
    ];

    for (indicator, server, expected_label, expected_variant) in non_ready_cases {
        bar.lsp_status = LspStatusState::new(indicator, server.map(str::to_owned));
        assert!(
            !bar.is_lsp_ready(),
            "file-save Ready must never imply LSP ready for {expected_label}"
        );
        assert_eq!(bar.format_lsp_label(), expected_label);
        assert_eq!(bar.lsp_status.state.badge_variant(), expected_variant);
    }

    // Only real LspStatusIndicator::Ready yields is_lsp_ready() == true.
    bar.lsp_status = LspStatusState::ready("jdt.ls");
    assert!(bar.is_lsp_ready());
    assert_eq!(bar.format_lsp_label(), "LSP (jdt.ls): ready");
    assert_eq!(bar.lsp_status.state.badge_variant(), BadgeVariant::Success);
}

#[test]
fn port_states_distinguish_missing_starting_listening_mismatch_and_exited() {
    // Distinct readable port states (missing, reserved, listening, mismatch, exited).
    assert_eq!(StatusBarPortState::None.format_label(), "Port: none");
    assert_eq!(StatusBarPortState::None.confirmed_port(), None);
    assert_eq!(StatusBarPortState::None.open_url(), None);
    assert_eq!(
        StatusBarPortState::None.badge_variant(),
        BadgeVariant::Muted
    );

    let reserved_with_port =
        StatusBarPortState::from_badge(Some(&reserved_badge("wt-1", Some(8180), 100)));
    assert_eq!(reserved_with_port.format_label(), "Port: :8180 (starting)");
    assert_eq!(reserved_with_port.confirmed_port(), None);
    assert_eq!(reserved_with_port.open_url(), None);
    assert_eq!(reserved_with_port.badge_variant(), BadgeVariant::Accent);

    let reserved_offset_only =
        StatusBarPortState::from_badge(Some(&reserved_badge("wt-1", None, 200)));
    assert_eq!(reserved_offset_only.format_label(), "Port: +200 (starting)");
    assert_eq!(reserved_offset_only.confirmed_port(), None);

    let listening =
        StatusBarPortState::from_badge(Some(&listening_badge("wt-1", 8180, Some(8180))));
    assert_eq!(listening.format_label(), "Port: :8180");
    assert_eq!(listening.confirmed_port(), Some(8180));
    assert_eq!(listening.open_url(), Some("http://127.0.0.1:8180/"));
    assert_eq!(listening.badge_variant(), BadgeVariant::Success);

    let mismatch = StatusBarPortState::from_badge(Some(&listening_badge("wt-1", 8181, Some(8180))));
    assert_eq!(mismatch.format_label(), "Port: :8181 (cfg :8180)");
    assert_eq!(mismatch.confirmed_port(), Some(8181));
    assert_eq!(mismatch.badge_variant(), BadgeVariant::Warning);

    let exited = StatusBarPortState::from_badge(Some(&exited_badge("wt-1", Some(0))));
    assert_eq!(exited.format_label(), "Port: stopped");
    assert_eq!(exited.confirmed_port(), None);
    assert_eq!(exited.open_url(), None);
    assert_eq!(exited.badge_variant(), BadgeVariant::Muted);
}

#[test]
fn covers_active_hibernated_and_error_projects_in_status_bar() {
    let mut bar = StatusBarState::default();

    // Active project
    bar.switch_context(StatusBarContextSnapshot {
        context: ctx_key("proj-active", "main"),
        worktree_path: PathBuf::from("/workspace/active"),
        worktree_slot: WorktreeAccentSlot::Main,
        git_branch: "main".to_owned(),
        project_health: ProjectHealthStatus::Active,
        port_state: StatusBarPortState::from_badge(Some(&listening_badge(
            "main",
            3000,
            Some(3000),
        ))),
        lsp_status: LspStatusState::ready("tsserver"),
        active_project_ram_mb: Some(256),
        sleeping_projects: 2,
        config_toml_path: Some(PathBuf::from("/workspace/active/config.toml")),
    });
    assert_eq!(bar.project_health, ProjectHealthStatus::Active);
    assert!(bar.is_lsp_ready());
    assert_eq!(
        bar.format_ram_and_sleeping_label(),
        "RAM 256 MB · 2 sleeping"
    );

    // Hibernated project
    bar.switch_context(StatusBarContextSnapshot {
        context: ctx_key("proj-hib", "main"),
        worktree_path: PathBuf::from("/workspace/hibernated"),
        worktree_slot: WorktreeAccentSlot::Main,
        git_branch: "main".to_owned(),
        project_health: ProjectHealthStatus::Hibernated,
        port_state: StatusBarPortState::None,
        lsp_status: LspStatusState::hibernated(None),
        active_project_ram_mb: None,
        sleeping_projects: 3,
        config_toml_path: None,
    });
    assert_eq!(bar.project_health, ProjectHealthStatus::Hibernated);
    assert!(!bar.is_lsp_ready());
    assert_eq!(bar.format_lsp_label(), "LSP: sleeping");
    assert_eq!(bar.format_port_label(), "Port: none");
    assert_eq!(bar.format_ram_and_sleeping_label(), "RAM 0 MB · 3 sleeping");

    // Error project
    bar.switch_context(StatusBarContextSnapshot {
        context: ctx_key("proj-err", "wt-err"),
        worktree_path: PathBuf::from("/workspace/broken"),
        worktree_slot: WorktreeAccentSlot::Wt1,
        git_branch: "feat/broken".to_owned(),
        project_health: ProjectHealthStatus::Error,
        port_state: StatusBarPortState::None,
        lsp_status: LspStatusState::failed(Some("jdt.ls".to_owned()), "Gradle sync failed"),
        active_project_ram_mb: Some(48),
        sleeping_projects: 2,
        config_toml_path: None,
    });
    assert_eq!(bar.project_health, ProjectHealthStatus::Error);
    assert!(!bar.is_lsp_ready());
    assert_eq!(bar.format_lsp_label(), "LSP (jdt.ls): error");
    assert_eq!(
        bar.lsp_status.state.error_reason(),
        Some("Gradle sync failed")
    );
    assert_eq!(bar.lsp_status.state.badge_variant(), BadgeVariant::Error);
    assert_eq!(
        bar.format_ram_and_sleeping_label(),
        "RAM 48 MB · 2 sleeping"
    );
}

#[test]
fn worktree_indicator_colors_never_use_alarming_amber_or_red_status_colors() {
    let status = StatusTokens::default();
    let wt_tokens = WorktreeTokens::default();
    let slots = [
        WorktreeAccentSlot::Main,
        WorktreeAccentSlot::Wt1,
        WorktreeAccentSlot::Wt2,
        WorktreeAccentSlot::Wt3,
        WorktreeAccentSlot::Wt4,
    ];

    let is_alarming_warm = |c: RgbaColor| -> bool {
        // Red or amber hues have strongly dominant red channel over blue.
        c.r > 180 && c.b < 90 && (i16::from(c.r) - i16::from(c.b)) > 110
    };

    for slot in slots {
        let bar = StatusBarState {
            worktree_slot: slot,
            ..StatusBarState::default()
        };
        let color = bar.worktree_indicator_color(&wt_tokens);
        assert_ne!(
            color, status.blocked_staging,
            "worktree slot {slot:?} must not use amber/blocked status color"
        );
        assert_ne!(
            color, status.error_breakpoint_destruction_prod,
            "worktree slot {slot:?} must not use red/error status color"
        );
        assert!(
            !is_alarming_warm(color),
            "worktree slot {slot:?} color {color:?} looks like an alarming warm red/amber"
        );
    }
}
