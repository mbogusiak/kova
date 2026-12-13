//! Headless host bridge syncing [`WorkspaceLifecycleSnapshot`] and [`LspLifecycleState`]
//! (`kova_lsp_dap`) into `kova_ui`'s [`ProjectRailModel`] and [`StatusBarState`]
//! (`KOVA-112`, `KOVA-113`).

use std::path::PathBuf;

use kova_core::{ActiveWorkspaceContext, WorktreeContextKey, WorktreePortBadge};
use kova_lsp_dap::lsp::LspLifecycleState;
use kova_lsp_dap::manager::{
    ProjectLifecycleSnapshot, ProjectLifecycleState, WorkspaceLifecycleSnapshot,
};
use kova_ui::{
    LspStatusIndicator, LspStatusState, ProjectHealthStatus, ProjectRailModel,
    StatusBarContextSnapshot, StatusBarPortState, StatusBarState, WorktreeAccentSlot,
};

/// Maps a [`ProjectLifecycleSnapshot`] to the [`ProjectHealthStatus`] badge shown in the rail
/// and status bar.
#[must_use]
pub const fn project_health_for_snapshot(
    snapshot: &ProjectLifecycleSnapshot,
) -> ProjectHealthStatus {
    match snapshot.state {
        ProjectLifecycleState::Hibernated { .. } => ProjectHealthStatus::Hibernated,
        ProjectLifecycleState::Hibernating | ProjectLifecycleState::Waking => {
            ProjectHealthStatus::Working
        }
        ProjectLifecycleState::Failed(_) => ProjectHealthStatus::Error,
        ProjectLifecycleState::Cold
        | ProjectLifecycleState::Active
        | ProjectLifecycleState::Idle => {
            if snapshot.has_foreground_run_debug {
                ProjectHealthStatus::Running
            } else {
                ProjectHealthStatus::Active
            }
        }
    }
}

/// Maps a real `kova_lsp_dap` [`LspLifecycleState`] to `kova_ui`'s [`LspStatusIndicator`]
/// (`KOVA-113`).
///
/// `None` maps strictly to [`LspStatusIndicator::None`] — never to [`LspStatusIndicator::Ready`].
#[must_use]
pub fn lsp_status_indicator_from_lifecycle(
    state: Option<&LspLifecycleState>,
) -> LspStatusIndicator {
    match state {
        None => LspStatusIndicator::None,
        Some(LspLifecycleState::Stopped) => LspStatusIndicator::Stopped,
        Some(LspLifecycleState::Starting) => LspStatusIndicator::Starting,
        Some(LspLifecycleState::Initializing) => LspStatusIndicator::Initializing,
        Some(LspLifecycleState::IndexingProject) => LspStatusIndicator::Indexing,
        Some(LspLifecycleState::Ready) => LspStatusIndicator::Ready,
        Some(LspLifecycleState::ShuttingDown) => LspStatusIndicator::ShuttingDown,
        Some(LspLifecycleState::Hibernated) => LspStatusIndicator::Hibernated,
        Some(LspLifecycleState::Failed(reason)) => LspStatusIndicator::Failed(reason.clone()),
    }
}

/// Builds a [`LspStatusState`] from an optional real [`LspLifecycleState`] and server name.
#[must_use]
pub fn lsp_status_state_from_lifecycle(
    state: Option<&LspLifecycleState>,
    server_name: Option<String>,
) -> LspStatusState {
    LspStatusState::new(lsp_status_indicator_from_lifecycle(state), server_name)
}

/// Applies a [`WorkspaceLifecycleSnapshot`] to `rail` and `status_bar`, updating per-project
/// hibernation flags, RAM accounting (MiB), health badges, active-project RAM/health, and the
/// sleeping-project counter.
pub fn apply_workspace_lifecycle_to_ui(
    snapshot: &WorkspaceLifecycleSnapshot,
    rail: &mut ProjectRailModel,
    status_bar: &mut StatusBarState,
) {
    for project in &snapshot.projects {
        let status = project_health_for_snapshot(project);
        let hibernated = project.state.is_hibernated();
        let ram_mb = project.ram.total_rss_mb();
        rail.apply_project_lifecycle(&project.project_root, hibernated, ram_mb, status);
    }
    status_bar.sleeping_projects = snapshot.sleeping_project_count;

    let active_project = status_bar
        .worktree_path
        .as_deref()
        .and_then(|wt| {
            snapshot
                .projects
                .iter()
                .find(|p| wt == p.project_root || wt.starts_with(&p.project_root))
        })
        .or_else(|| snapshot.projects.iter().find(|p| p.is_active));

    if let Some(project) = active_project {
        status_bar.project_health = project_health_for_snapshot(project);
        status_bar.active_project_ram_mb = (!project.state.is_hibernated())
            .then(|| {
                project
                    .ram
                    .total_rss_mb()
                    .filter(|&mb| mb > 0)
                    .map(u64::from)
            })
            .flatten();
        match &project.state {
            ProjectLifecycleState::Hibernated { .. } => {
                status_bar.lsp_status.state = LspStatusIndicator::Hibernated;
            }
            ProjectLifecycleState::Failed(reason) => {
                status_bar.lsp_status.state = LspStatusIndicator::Failed(reason.clone());
            }
            _ => {}
        }
    }
}

/// Inputs required to construct an atomic [`StatusBarContextSnapshot`] for an active worktree
/// (`KOVA-113`).
#[derive(Debug)]
pub struct StatusBarHostContext<'a> {
    /// Active `(ProjectId, WorktreeId)` and physical worktree root.
    pub active: &'a ActiveWorkspaceContext,
    /// Non-alarming accent slot assigned to the active worktree.
    pub worktree_slot: WorktreeAccentSlot,
    /// Active Git branch label.
    pub git_branch: String,
    /// Workspace-wide lifecycle snapshot (RAM, health, sleeping count).
    pub lifecycle: Option<&'a WorkspaceLifecycleSnapshot>,
    /// Optional port badge for the active worktree.
    pub port_badge: Option<&'a WorktreePortBadge>,
    /// Optional real LSP lifecycle state for the active worktree.
    pub lsp_state: Option<&'a LspLifecycleState>,
    /// Optional language server name (e.g. `"jdt.ls"`, `"tsserver"`).
    pub lsp_server_name: Option<String>,
    /// Optional `config.toml` / `settings.toml` path.
    pub config_toml_path: Option<PathBuf>,
}

/// Builds a complete [`StatusBarContextSnapshot`] for atomic context switching (`KOVA-113`).
#[must_use]
pub fn build_status_bar_context_snapshot(
    input: StatusBarHostContext<'_>,
) -> StatusBarContextSnapshot {
    let matching_project = input.lifecycle.and_then(|snap| {
        snap.projects
            .iter()
            .find(|p| p.project_root == input.active.project_root)
            .or_else(|| snap.projects.iter().find(|p| p.is_active))
    });

    let project_health = matching_project.map_or(ProjectHealthStatus::Active, |project| {
        project_health_for_snapshot(project)
    });
    let active_project_ram_mb = matching_project.and_then(|project| {
        (!project.state.is_hibernated())
            .then(|| {
                project
                    .ram
                    .total_rss_mb()
                    .filter(|&mb| mb > 0)
                    .map(u64::from)
            })
            .flatten()
    });
    let sleeping_projects = input
        .lifecycle
        .map_or(0, |snap| snap.sleeping_project_count);

    let mut lsp_status = lsp_status_state_from_lifecycle(input.lsp_state, input.lsp_server_name);
    if matches!(lsp_status.state, LspStatusIndicator::None)
        && let Some(project) = matching_project
    {
        match &project.state {
            ProjectLifecycleState::Hibernated { .. } => {
                lsp_status.state = LspStatusIndicator::Hibernated;
            }
            ProjectLifecycleState::Failed(reason) => {
                lsp_status.state = LspStatusIndicator::Failed(reason.clone());
            }
            _ => {}
        }
    }

    StatusBarContextSnapshot {
        context: WorktreeContextKey::new(
            input.active.project_id.clone(),
            input.active.worktree_id.clone(),
        ),
        worktree_path: input.active.worktree_root.clone(),
        worktree_slot: input.worktree_slot,
        git_branch: input.git_branch,
        project_health,
        port_state: StatusBarPortState::from_badge(input.port_badge),
        lsp_status,
        active_project_ram_mb,
        sleeping_projects,
        config_toml_path: input.config_toml_path,
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "unit tests abort with clear failure context"
)]
mod tests {
    use std::path::PathBuf;

    use kova_core::{
        ListeningEndpoint, PortLifecycleState, ProjectId as CoreProjectId, RecentProject,
        WorktreeId,
    };
    use kova_lsp_dap::manager::{ProjectId, ProjectRamAccounting};

    use super::*;

    #[test]
    fn syncs_hibernation_state_ram_and_sleeping_count_to_ui_models() {
        let root_a = PathBuf::from("/tmp/proj-a");
        let root_b = PathBuf::from("/tmp/proj-b");
        let root_c = PathBuf::from("/tmp/proj-c");

        let mut rail = ProjectRailModel::default();
        rail.sync_projects(
            Some(&root_a),
            Some("main"),
            &[
                RecentProject {
                    root: root_b.clone(),
                    name: "proj-b".to_owned(),
                },
                RecentProject {
                    root: root_c.clone(),
                    name: "proj-c".to_owned(),
                },
            ],
            false,
        );
        let mut status_bar = StatusBarState::default();

        let snapshot = WorkspaceLifecycleSnapshot {
            projects: vec![
                ProjectLifecycleSnapshot {
                    project_id: ProjectId::new("a"),
                    project_root: root_a.clone(),
                    state: ProjectLifecycleState::Active,
                    is_active: true,
                    active_worktree: Some("main".to_owned()),
                    has_foreground_run_debug: true,
                    ram: ProjectRamAccounting {
                        jvm_lsp_rss_bytes: 256 * 1024 * 1024,
                        ts_lsp_rss_bytes: 64 * 1024 * 1024,
                        dart_lsp_rss_bytes: 0,
                        db_worker_rss_bytes: 32 * 1024 * 1024,
                        last_freed_rss_bytes: 0,
                    },
                    running_interactive_sessions: 1,
                    suspended_interactive_sessions: 0,
                },
                ProjectLifecycleSnapshot {
                    project_id: ProjectId::new("b"),
                    project_root: root_b.clone(),
                    state: ProjectLifecycleState::Hibernated {
                        hibernated_at_unix_s: 1_700_000_000,
                        diagnostics_preserved: 3,
                        db_connections_saved: 1,
                        rss_freed_bytes: 200 * 1024 * 1024,
                    },
                    is_active: false,
                    active_worktree: None,
                    has_foreground_run_debug: false,
                    ram: ProjectRamAccounting {
                        last_freed_rss_bytes: 200 * 1024 * 1024,
                        ..ProjectRamAccounting::default()
                    },
                    running_interactive_sessions: 1,
                    suspended_interactive_sessions: 0,
                },
                ProjectLifecycleSnapshot {
                    project_id: ProjectId::new("c"),
                    project_root: root_c.clone(),
                    state: ProjectLifecycleState::Hibernated {
                        hibernated_at_unix_s: 1_700_000_010,
                        diagnostics_preserved: 0,
                        db_connections_saved: 0,
                        rss_freed_bytes: 100 * 1024 * 1024,
                    },
                    is_active: false,
                    active_worktree: None,
                    has_foreground_run_debug: false,
                    ram: ProjectRamAccounting::default(),
                    running_interactive_sessions: 0,
                    suspended_interactive_sessions: 0,
                },
            ],
            sleeping_project_count: 2,
            total_jvm_lsp_rss_bytes: 256 * 1024 * 1024,
            total_ts_lsp_rss_bytes: 64 * 1024 * 1024,
            total_dart_lsp_rss_bytes: 0,
            total_db_worker_rss_bytes: 32 * 1024 * 1024,
        };

        apply_workspace_lifecycle_to_ui(&snapshot, &mut rail, &mut status_bar);

        assert_eq!(status_bar.sleeping_projects, 2);
        assert_eq!(status_bar.active_project_ram_mb, Some(352));
        assert_eq!(status_bar.project_health, ProjectHealthStatus::Running);
        assert_eq!(
            status_bar.format_ram_and_sleeping_label(),
            "RAM 352 MB · 2 sleeping"
        );
        assert_eq!(
            status_bar.format_sleeping_projects_label().as_deref(),
            Some("2 sleeping")
        );
        assert_eq!(rail.sleeping_project_count(), 2);
        assert_eq!(rail.entries[0].status, ProjectHealthStatus::Running);
        assert_eq!(rail.entries[0].ram_mb, Some(352));
        assert!(!rail.entries[0].hibernated);
        assert_eq!(rail.entries[1].status, ProjectHealthStatus::Hibernated);
        assert!(rail.entries[1].hibernated);
        assert_eq!(rail.entries[1].ram_mb, None);
    }

    #[test]
    fn maps_all_real_lsp_lifecycle_states_and_keeps_missing_lsp_distinct() {
        assert_eq!(
            lsp_status_indicator_from_lifecycle(None),
            LspStatusIndicator::None
        );
        assert_eq!(
            lsp_status_indicator_from_lifecycle(Some(&LspLifecycleState::Stopped)),
            LspStatusIndicator::Stopped
        );
        assert_eq!(
            lsp_status_indicator_from_lifecycle(Some(&LspLifecycleState::Starting)),
            LspStatusIndicator::Starting
        );
        assert_eq!(
            lsp_status_indicator_from_lifecycle(Some(&LspLifecycleState::Initializing)),
            LspStatusIndicator::Initializing
        );
        assert_eq!(
            lsp_status_indicator_from_lifecycle(Some(&LspLifecycleState::IndexingProject)),
            LspStatusIndicator::Indexing
        );
        assert_eq!(
            lsp_status_indicator_from_lifecycle(Some(&LspLifecycleState::Ready)),
            LspStatusIndicator::Ready
        );
        assert_eq!(
            lsp_status_indicator_from_lifecycle(Some(&LspLifecycleState::ShuttingDown)),
            LspStatusIndicator::ShuttingDown
        );
        assert_eq!(
            lsp_status_indicator_from_lifecycle(Some(&LspLifecycleState::Hibernated)),
            LspStatusIndicator::Hibernated
        );
        assert_eq!(
            lsp_status_indicator_from_lifecycle(Some(&LspLifecycleState::Failed(
                "JDK missing".to_owned()
            ))),
            LspStatusIndicator::Failed("JDK missing".to_owned())
        );
    }

    fn sample_multi_state_lifecycle(
        root_active: &std::path::Path,
        root_hibernated: &std::path::Path,
        root_error: &std::path::Path,
    ) -> WorkspaceLifecycleSnapshot {
        WorkspaceLifecycleSnapshot {
            projects: vec![
                ProjectLifecycleSnapshot {
                    project_id: ProjectId::new("active"),
                    project_root: root_active.to_path_buf(),
                    state: ProjectLifecycleState::Active,
                    is_active: true,
                    active_worktree: Some("feat-1".to_owned()),
                    has_foreground_run_debug: false,
                    ram: ProjectRamAccounting {
                        jvm_lsp_rss_bytes: 128 * 1024 * 1024,
                        ..ProjectRamAccounting::default()
                    },
                    running_interactive_sessions: 0,
                    suspended_interactive_sessions: 0,
                },
                ProjectLifecycleSnapshot {
                    project_id: ProjectId::new("hib"),
                    project_root: root_hibernated.to_path_buf(),
                    state: ProjectLifecycleState::Hibernated {
                        hibernated_at_unix_s: 1_700_000_000,
                        diagnostics_preserved: 2,
                        db_connections_saved: 0,
                        rss_freed_bytes: 180 * 1024 * 1024,
                    },
                    is_active: false,
                    active_worktree: None,
                    has_foreground_run_debug: false,
                    ram: ProjectRamAccounting::default(),
                    running_interactive_sessions: 0,
                    suspended_interactive_sessions: 0,
                },
                ProjectLifecycleSnapshot {
                    project_id: ProjectId::new("err"),
                    project_root: root_error.to_path_buf(),
                    state: ProjectLifecycleState::Failed("Gradle import failed".to_owned()),
                    is_active: false,
                    active_worktree: None,
                    has_foreground_run_debug: false,
                    ram: ProjectRamAccounting::default(),
                    running_interactive_sessions: 0,
                    suspended_interactive_sessions: 0,
                },
            ],
            sleeping_project_count: 1,
            total_jvm_lsp_rss_bytes: 128 * 1024 * 1024,
            total_ts_lsp_rss_bytes: 0,
            total_dart_lsp_rss_bytes: 0,
            total_db_worker_rss_bytes: 0,
        }
    }

    fn make_test_context(
        project_name: &str,
        worktree_name: &str,
        project_root: PathBuf,
        worktree_root: PathBuf,
    ) -> ActiveWorkspaceContext {
        let temp_base = std::env::temp_dir().join("kova-113-project-lifecycle-tests");
        let paths = kova_config::KovaPaths::from_roots(
            temp_base.join("config"),
            temp_base.join("data"),
            temp_base.join("cache"),
        )
        .expect("create test KovaPaths");
        let pdir = temp_base.join("projects").join(project_name);
        let wdir = temp_base.join("worktrees").join(worktree_name);
        std::fs::create_dir_all(&pdir).expect("create project test dir");
        std::fs::create_dir_all(&wdir).expect("create worktree test dir");
        ActiveWorkspaceContext {
            project_id: CoreProjectId::from_root(&pdir, &paths).expect("derive project id"),
            project_root,
            worktree_id: WorktreeId::from_root(&wdir, &paths).expect("derive worktree id"),
            worktree_root,
        }
    }

    #[test]
    fn builds_context_snapshots_for_active_hibernated_and_error_projects() {
        let root_active = PathBuf::from("/tmp/proj-active");
        let root_hibernated = PathBuf::from("/tmp/proj-hibernated");
        let root_error = PathBuf::from("/tmp/proj-error");
        let lifecycle = sample_multi_state_lifecycle(&root_active, &root_hibernated, &root_error);

        let active_ctx = make_test_context(
            "proj-active",
            "wt-1",
            root_active.clone(),
            root_active.join("wt-1"),
        );
        let listening_badge = WorktreePortBadge {
            worktree_id: active_ctx.worktree_id.clone(),
            run_id: 7,
            service_label: "API".to_owned(),
            configured_offset: 100,
            configured_port: Some(8180),
            active_port: Some(8180),
            open_url: Some("http://127.0.0.1:8180/".to_owned()),
            state: PortLifecycleState::Listening {
                endpoint: ListeningEndpoint {
                    scheme: "http".to_owned(),
                    host: "127.0.0.1".to_owned(),
                    port: 8180,
                    path: "/".to_owned(),
                },
            },
        };

        let mut status_bar = StatusBarState::default();
        let active_snap = build_status_bar_context_snapshot(StatusBarHostContext {
            active: &active_ctx,
            worktree_slot: WorktreeAccentSlot::Wt1,
            git_branch: "feat/status-bar".to_owned(),
            lifecycle: Some(&lifecycle),
            port_badge: Some(&listening_badge),
            lsp_state: Some(&LspLifecycleState::Ready),
            lsp_server_name: Some("jdt.ls".to_owned()),
            config_toml_path: Some(PathBuf::from("/tmp/config.toml")),
        });
        status_bar.switch_context(active_snap);
        assert_eq!(status_bar.project_health, ProjectHealthStatus::Active);
        assert_eq!(status_bar.port_state.confirmed_port(), Some(8180));
        assert_eq!(status_bar.format_port_label(), "Port: :8180");
        assert!(status_bar.is_lsp_ready());
        assert_eq!(status_bar.format_lsp_label(), "LSP (jdt.ls): ready");
        assert_eq!(
            status_bar.format_ram_and_sleeping_label(),
            "RAM 128 MB · 1 sleeping"
        );

        // Switch to hibernated project: zero stale port/LSP/RAM from previous project.
        let hib_ctx = make_test_context(
            "proj-hib",
            "main-hib",
            root_hibernated.clone(),
            root_hibernated,
        );
        let hib_snap = build_status_bar_context_snapshot(StatusBarHostContext {
            active: &hib_ctx,
            worktree_slot: WorktreeAccentSlot::Main,
            git_branch: "main".to_owned(),
            lifecycle: Some(&lifecycle),
            port_badge: None,
            lsp_state: None,
            lsp_server_name: None,
            config_toml_path: Some(PathBuf::from("/tmp/config.toml")),
        });
        status_bar.switch_context(hib_snap);
        assert_eq!(status_bar.project_health, ProjectHealthStatus::Hibernated);
        assert_eq!(status_bar.port_state.confirmed_port(), None);
        assert_eq!(status_bar.format_port_label(), "Port: none");
        assert!(!status_bar.is_lsp_ready());
        assert_eq!(status_bar.format_lsp_label(), "LSP: sleeping");
        assert_eq!(status_bar.active_project_ram_mb, None);
        assert_eq!(
            status_bar.format_ram_and_sleeping_label(),
            "RAM 0 MB · 1 sleeping"
        );

        // Switch to error project: error health + LSP error state, no stale port.
        let err_ctx = make_test_context("proj-err", "main-err", root_error.clone(), root_error);
        let err_snap = build_status_bar_context_snapshot(StatusBarHostContext {
            active: &err_ctx,
            worktree_slot: WorktreeAccentSlot::Main,
            git_branch: "main".to_owned(),
            lifecycle: Some(&lifecycle),
            port_badge: None,
            lsp_state: None,
            lsp_server_name: None,
            config_toml_path: Some(PathBuf::from("/tmp/config.toml")),
        });
        status_bar.switch_context(err_snap);
        assert_eq!(status_bar.project_health, ProjectHealthStatus::Error);
        assert!(!status_bar.is_lsp_ready());
        assert_eq!(status_bar.format_lsp_label(), "LSP: error");
        assert_eq!(
            status_bar.lsp_status.state.error_reason(),
            Some("Gradle import failed")
        );
    }
}
