//! UI headless tests for the 44px single-row worktree top bar, global `Blocked` queue (`⌘J`),
//! `+ Task` (`⌘N`) modal, and `Finish` confirmation state machine (`KOVA-097`).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests abort with clear failure context"
)]

use std::path::PathBuf;
use std::sync::OnceLock;

use kova_config::KovaPaths;
use kova_core::{Platform, ProjectId, WorktreeId};
use kova_theme::{RgbaColor, StatusTokens, WorktreeTokens};
use kova_ui::app_menu::menu_key_bindings;
use kova_ui::dock::{
    DockLayoutState, DockToolId, FocusedRegion, LayoutDensity, PaneId, SplitTree,
    TITLEBAR_HEIGHT_PX, WORKTREE_BAR_HEIGHT_PX, compute_region_rects,
};
use kova_ui::{
    BlockedQueueItem, BlockedQueueKeyOutcome, BlockedQueueModel, BlockedQueueSnapshot,
    FinishActionKind, FinishMenuModel, FinishOutcome, NewTaskKeyOutcome, NewTaskWorktreeModal,
    WorktreeAccentSlot, WorktreeAgentStatus, WorktreeBarItem, WorktreeBarSnapshot,
    WorktreeHostCommand, WorktreeItemMenuAction, WorktreeTopBarModel,
};

fn test_base_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join("kova-097-ui-tests");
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

fn make_item(
    project: &str,
    worktree: &str,
    is_main_base: bool,
    branch: &str,
    status: WorktreeAgentStatus,
    changed_count: usize,
) -> WorktreeBarItem {
    WorktreeBarItem {
        project_id: pid(project),
        worktree_id: wid(worktree),
        is_main_base,
        accent: if is_main_base {
            WorktreeAccentSlot::Main
        } else {
            WorktreeAccentSlot::Wt1
        },
        branch: branch.to_owned(),
        agent_glyph: "◈",
        status,
        changed_count,
        is_dirty: changed_count > 0,
        is_locked: false,
        has_running_agent: status == WorktreeAgentStatus::Working,
        root_path: Some(PathBuf::from(format!("/work/{project}/{worktree}"))),
        dirty_preview: if changed_count > 0 {
            vec!["src/lib.rs".to_owned()]
        } else {
            Vec::new()
        },
    }
}

#[test]
fn geometry_reserves_44px_worktree_bar_and_never_wraps_to_second_row() {
    assert!((WORKTREE_BAR_HEIGHT_PX - 44.0).abs() < f32::EPSILON);

    let layout = DockLayoutState {
        right_open: Some(DockToolId::Structure),
        bottom_open: Some(DockToolId::Problems),
        ..DockLayoutState::default()
    };
    let split = SplitTree::new(PaneId(1));
    let rects = compute_region_rects(1440.0, 900.0, &layout, &split, LayoutDensity::Islands, true);
    let expected_top = TITLEBAR_HEIGHT_PX + WORKTREE_BAR_HEIGHT_PX;

    for (region, rect) in &rects {
        if *region != FocusedRegion::BottomPanel {
            assert!(
                (rect.y - expected_top).abs() < 0.01,
                "region {region:?} top should start right below titlebar + 44px worktree bar"
            );
        }
    }

    for count in [1usize, 4, 10] {
        let mut model = WorktreeTopBarModel::new();
        let mut items = vec![make_item(
            "proj-a",
            "wt-main",
            true,
            "main",
            WorktreeAgentStatus::Idle,
            0,
        )];
        for idx in 1..count {
            items.push(make_item(
                "proj-a",
                &format!("wt-{idx}"),
                false,
                &format!("feat/task-{idx}"),
                WorktreeAgentStatus::Working,
                idx,
            ));
        }
        assert!(model.apply_snapshot(WorktreeBarSnapshot {
            project_id: pid("proj-a"),
            active_worktree_id: wid("wt-main"),
            items,
        }));

        let metrics = model.layout_metrics(900.0);
        assert!((metrics.height_px - 44.0).abs() < f32::EPSILON);
        assert_eq!(metrics.row_count, 1, "must never wrap onto a second row");
        assert_eq!(metrics.item_count, count);
        if count >= 4 {
            assert!(metrics.horizontal_overflow);
        }

        // Every item carries required fields (glyph, status, branch, changed_count, menu).
        for item in model.items() {
            assert_ne!(item.agent_glyph, "");
            assert_ne!(item.status.glyph(), "");
            assert_ne!(item.branch, "");
            assert_ne!(model.item_menu_actions(&item.worktree_id).len(), 0);
        }
    }
}

#[test]
fn main_base_is_always_first_default_and_protected() {
    let mut model = WorktreeTopBarModel::new();
    // Feed unsorted items where linked worktree comes before main BASE.
    let linked = make_item(
        "proj-a",
        "wt-1",
        false,
        "feat/alpha",
        WorktreeAgentStatus::Working,
        2,
    );
    let main_base = make_item(
        "proj-a",
        "wt-main",
        true,
        "main",
        WorktreeAgentStatus::Idle,
        0,
    );

    assert!(model.apply_snapshot(WorktreeBarSnapshot {
        project_id: pid("proj-a"),
        active_worktree_id: wid("wt-missing"),
        items: vec![linked, main_base],
    }));

    assert_eq!(model.items().len(), 2);
    assert!(model.items()[0].is_main_base, "main BASE must be index 0");
    assert_eq!(model.items()[0].accent, WorktreeAccentSlot::Main);
    assert_eq!(
        model.active_worktree_id(),
        Some(&wid("wt-main")),
        "missing active worktree falls back to main BASE"
    );

    let main_menu = model.item_menu_actions(&wid("wt-main"));
    assert!(
        main_menu
            .iter()
            .any(|(action, enabled)| *action == WorktreeItemMenuAction::Remove && !enabled),
        "main BASE must disable Remove in item menu"
    );

    let mut finish = FinishMenuModel::new();
    finish.open_for(model.items()[0].clone());
    assert_eq!(
        finish.select_action(FinishActionKind::CleanupWorktree),
        FinishOutcome::Ignored
    );
    assert_eq!(
        finish.select_action(FinishActionKind::LocalMerge),
        FinishOutcome::Ignored
    );
}

#[test]
fn kova_095_status_and_worktree_tokens_are_mapped_without_alarm_overlap() {
    let status = StatusTokens::default();
    let worktree = WorktreeTokens::default();
    let muted = RgbaColor::rgb(0x6E, 0x73, 0x80);

    assert_eq!(
        WorktreeAgentStatus::Blocked.color(&status, muted),
        RgbaColor::rgb(0xE5, 0xA0, 0x0D)
    );
    assert_eq!(
        WorktreeAgentStatus::Error.color(&status, muted),
        RgbaColor::rgb(0xE0, 0x52, 0x52)
    );
    assert_eq!(
        WorktreeAgentStatus::Ready.color(&status, muted),
        RgbaColor::rgb(0x3F, 0xB9, 0x50)
    );
    assert_eq!(
        WorktreeAgentStatus::Working.color(&status, muted),
        RgbaColor::rgb(0x3B, 0x82, 0xF6)
    );

    assert_eq!(
        WorktreeAccentSlot::Main.color(&worktree),
        RgbaColor::rgb(0x64, 0x74, 0x8B)
    );
    let alarm_colors = [
        status.blocked_staging,
        status.error_breakpoint_destruction_prod,
    ];
    for slot in [
        WorktreeAccentSlot::Main,
        WorktreeAccentSlot::Wt1,
        WorktreeAccentSlot::Wt2,
        WorktreeAccentSlot::Wt3,
        WorktreeAccentSlot::Wt4,
    ] {
        assert!(
            !alarm_colors.contains(&slot.color(&worktree)),
            "worktree slot {slot:?} must never use an alarm status color"
        );
    }
}

#[test]
fn shortcuts_cmd_n_and_cmd_j_and_modals_emit_exact_commands() {
    for (platform, expected_n, expected_j) in [
        (Platform::MacOs, "cmd-n", "cmd-j"),
        (Platform::Linux, "ctrl-n", "ctrl-j"),
    ] {
        let bindings = menu_key_bindings(platform);
        let find = |action: &str| {
            bindings
                .iter()
                .find(|b| b.action().name() == action)
                .map(|b| {
                    b.keystrokes()
                        .iter()
                        .map(gpui::KeybindingKeystroke::unparse)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap()
        };
        assert_eq!(find("kova_menu::NewTaskWorktree"), expected_n);
        assert_eq!(find("kova_menu::OpenBlockedQueue"), expected_j);
    }

    // + Task modal keyboard flow.
    let mut modal = NewTaskWorktreeModal::new(pid("proj-a"), Some("main".to_owned()));
    assert_eq!(modal.handle_key("enter", None), NewTaskKeyOutcome::Consumed);
    assert!(modal.error.is_some());
    for ch in "feat/KOVA-097".chars() {
        let s = ch.to_string();
        assert_eq!(modal.handle_key(&s, Some(&s)), NewTaskKeyOutcome::Consumed);
    }
    let submitted = modal.handle_key("enter", None);
    assert_eq!(
        submitted,
        NewTaskKeyOutcome::Submit(WorktreeHostCommand::CreateTaskWorktree {
            project_id: pid("proj-a"),
            branch: "feat/KOVA-097".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: std::collections::BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
    );
    assert_eq!(modal.handle_key("escape", None), NewTaskKeyOutcome::Close);
}

#[test]
fn finish_menu_enforces_kova_093_confirmations_and_redaction() {
    // Clean linked worktree: CreatePr / LocalMerge dispatch immediately, CleanupWorktree confirms.
    let clean = make_item(
        "proj-a",
        "wt-clean",
        false,
        "feat/clean",
        WorktreeAgentStatus::Ready,
        0,
    );
    let mut finish = FinishMenuModel::new();
    finish.open_for(clean.clone());
    assert_eq!(
        finish.select_action(FinishActionKind::LocalMerge),
        FinishOutcome::Dispatch(WorktreeHostCommand::ExecuteFinish {
            project_id: pid("proj-a"),
            worktree_id: wid("wt-clean"),
            kind: FinishActionKind::LocalMerge,
            confirm_dirty: false,
        })
    );

    finish.open_for(clean);
    let outcome = finish.select_action(FinishActionKind::CleanupWorktree);
    assert!(matches!(outcome, FinishOutcome::NeedsConfirmation(_)));
    assert_eq!(
        finish.confirm(),
        Some(WorktreeHostCommand::ExecuteFinish {
            project_id: pid("proj-a"),
            worktree_id: wid("wt-clean"),
            kind: FinishActionKind::CleanupWorktree,
            confirm_dirty: false,
        })
    );

    // Dirty linked worktree: LocalMerge and CleanupWorktree require explicit confirmation.
    let mut dirty = make_item(
        "proj-a",
        "wt-dirty",
        false,
        "feat/dirty",
        WorktreeAgentStatus::Idle,
        2,
    );
    dirty.dirty_preview = vec!["API_TOKEN=supersecret123".to_owned()];
    finish.open_for(dirty);

    let outcome = finish.select_action(FinishActionKind::LocalMerge);
    let FinishOutcome::NeedsConfirmation(conf) = outcome else {
        panic!("dirty LocalMerge must enter confirmation");
    };
    assert!(conf.requires_dirty_confirmation);
    assert!(
        !conf.dirty_preview[0].contains("supersecret123"),
        "KOVA-093 redaction must scrub secret tokens from preview"
    );

    // Cancelling via Escape returns without mutating.
    assert_eq!(finish.handle_key("escape"), FinishOutcome::Consumed);
    assert!(finish.confirmation().is_none());

    // Confirming CleanupWorktree sends confirm_dirty: true.
    assert!(matches!(
        finish.select_action(FinishActionKind::CleanupWorktree),
        FinishOutcome::NeedsConfirmation(_)
    ));
    assert_eq!(
        finish.confirm(),
        Some(WorktreeHostCommand::ExecuteFinish {
            project_id: pid("proj-a"),
            worktree_id: wid("wt-dirty"),
            kind: FinishActionKind::CleanupWorktree,
            confirm_dirty: true,
        })
    );
}

fn make_blocked(
    project: &str,
    project_name: &str,
    worktree: &str,
    session_id: &str,
    agent_name: &str,
    reason_badge: &str,
    summary: &str,
) -> BlockedQueueItem {
    BlockedQueueItem {
        project_id: pid(project),
        project_name: project_name.to_owned(),
        worktree_id: wid(worktree),
        worktree_branch: "feat/shared".to_owned(),
        session_id: session_id.to_owned(),
        agent_name: agent_name.to_owned(),
        reason_badge: reason_badge.to_owned(),
        summary: summary.to_owned(),
        since: Some("1m".to_owned()),
    }
}

#[test]
fn project_switch_isolates_snapshots_and_blocked_queue_targets_exact_triple() {
    let mut bar = WorktreeTopBarModel::new();
    let mut finish = FinishMenuModel::new();

    let snap_a = WorktreeBarSnapshot {
        project_id: pid("proj-a"),
        active_worktree_id: wid("wt-a2"),
        items: vec![
            make_item(
                "proj-a",
                "wt-a-main",
                true,
                "main",
                WorktreeAgentStatus::Idle,
                0,
            ),
            make_item(
                "proj-a",
                "wt-a2",
                false,
                "feat/shared",
                WorktreeAgentStatus::Blocked,
                1,
            ),
        ],
    };
    assert!(bar.apply_snapshot(snap_a.clone()));
    finish.open_for(bar.items()[1].clone());
    assert!(finish.is_open());

    // Switch to project B: resets Finish menu and rejects late snapshot from project A.
    assert!(bar.set_project(pid("proj-b")));
    finish.reset();
    assert!(!finish.is_open());
    assert!(
        !bar.apply_snapshot(snap_a),
        "stale snapshot from project A must be rejected after switching to project B"
    );

    let snap_b = WorktreeBarSnapshot {
        project_id: pid("proj-b"),
        active_worktree_id: wid("wt-b-main"),
        items: vec![
            make_item(
                "proj-b",
                "wt-b-main",
                true,
                "main",
                WorktreeAgentStatus::Idle,
                0,
            ),
            make_item(
                "proj-b",
                "wt-b2",
                false,
                "feat/shared",
                WorktreeAgentStatus::Working,
                3,
            ),
        ],
    };
    assert!(bar.apply_snapshot(snap_b));
    assert_eq!(bar.current_project_id(), Some(&pid("proj-b")));
    assert_eq!(bar.active_worktree_id(), Some(&wid("wt-b-main")));
    assert!(
        bar.items()
            .iter()
            .all(|item| item.project_id == pid("proj-b"))
    );
}

#[test]
fn blocked_queue_targets_exact_cross_project_triple_and_redacts_secrets() {
    let mut bar = WorktreeTopBarModel::new();
    assert!(bar.set_project(pid("proj-b")));

    let mut queue = BlockedQueueModel::new();
    assert!(!queue.badge_is_alert());
    queue.apply_snapshot(BlockedQueueSnapshot {
        items: vec![
            make_blocked(
                "proj-a",
                "Alpha",
                "wt-a2",
                "sess-a2",
                "claude",
                "PERMISSION",
                "Run git push with token=ghp_secret999",
            ),
            make_blocked(
                "proj-b",
                "Beta",
                "wt-b2",
                "sess-b2",
                "codex",
                "QUESTION",
                "Pick schema migration strategy",
            ),
        ],
    });
    assert!(queue.badge_is_alert());
    assert_eq!(queue.count(), 2);
    assert!(!queue.items()[0].summary.contains("ghp_secret999"));

    // Selecting project A's blocked agent while in project B emits exact (proj-a, wt-a2, sess-a2)
    // without mutating project B's local top bar before host response.
    queue.open();
    let outcome = queue.handle_key("enter", None);
    assert_eq!(
        outcome,
        BlockedQueueKeyOutcome::Activate(WorktreeHostCommand::ActivateBlockedTarget {
            project_id: pid("proj-a"),
            worktree_id: wid("wt-a2"),
            session_id: "sess-a2".to_owned(),
        })
    );
    assert_eq!(bar.current_project_id(), Some(&pid("proj-b")));
}
