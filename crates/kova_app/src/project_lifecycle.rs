//! Headless host bridge syncing [`WorkspaceLifecycleSnapshot`] (`kova_lsp_dap`) into
//! `kova_ui`'s [`ProjectRailModel`] and [`StatusBarState`] (`KOVA-112`).

use kova_lsp_dap::manager::{
    ProjectLifecycleSnapshot, ProjectLifecycleState, WorkspaceLifecycleSnapshot,
};
use kova_ui::{ProjectHealthStatus, ProjectRailModel, StatusBarState};

/// Maps a [`ProjectLifecycleSnapshot`] to the [`ProjectHealthStatus`] badge shown in the rail.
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

/// Applies a [`WorkspaceLifecycleSnapshot`] to `rail` and `status_bar`, updating per-project
/// hibernation flags, RAM accounting (MiB), health badges, and the sleeping-project counter.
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
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use kova_core::RecentProject;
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
}
