//! Native menu bar wiring (`KOVA-049`, `KOVA-054`): `cx.set_menus`, the process-level menu
//! commands (Quit, Open Project, Open File, Recent Projects) and `Recent Projects` persistence.
//!
//! The menu tree and key bindings come from [`kova_ui::app_menu`]; the recent-projects list
//! is the headless [`RecentProjectsStore`] from `kova_core`, read and written only on the
//! `tokio` blocking pool so neither cold start nor the UI thread touch the disk.

use std::path::PathBuf;

use gpui::{App, PathPromptOptions, WindowHandle, WindowId};
use kova_config::KovaPaths;
use kova_core::{MAX_RECENT_PROJECTS_IN_MENU, RecentProject, RecentProjectsStore};
use kova_ui::app_menu::{
    CheckForUpdates, ClearRecentProjects, OpenFile, OpenProject, OpenProjectInNewWindow,
    OpenRecentProject, Quit, app_menus, bind_menu_keys,
};
use kova_ui::{StatusKind, WorkspaceShell};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::cli::FileTarget;
use crate::{AppEvent, AppHostState, ProcessEvent};

/// A change to the persisted `Recent Projects` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecentProjectsUpdate {
    /// Only read the list (startup).
    Load,
    /// `root` was opened: move it to the front.
    Record(PathBuf),
    /// `root` no longer exists: forget it.
    Remove(PathBuf),
    /// `Clear Recent Projects`.
    Clear,
}

/// Applies `update` to the store under `paths` and returns every remembered project whose
/// directory still exists, most recent first (the titlebar dropdown shows them all, the native
/// menu truncates to [`MAX_RECENT_PROJECTS_IN_MENU`]).
///
/// # Errors
///
/// Returns a human-readable message when the list cannot be written.
pub fn apply_recent_update(
    paths: KovaPaths,
    update: &RecentProjectsUpdate,
) -> Result<Vec<RecentProject>, String> {
    let mut store = RecentProjectsStore::load(paths);
    match update {
        RecentProjectsUpdate::Load => {}
        RecentProjectsUpdate::Record(root) => {
            store.record(root).map_err(|err| err.to_string())?;
        }
        RecentProjectsUpdate::Remove(root) => {
            store.remove(root).map_err(|err| err.to_string())?;
        }
        RecentProjectsUpdate::Clear => store.clear().map_err(|err| err.to_string())?,
    }
    Ok(store.menu_entries(usize::MAX))
}

/// Runs `update` on the blocking pool and reports [`ProcessEvent::RecentProjects`].
pub fn spawn_recent_update(
    runtime: &Handle,
    process_events: &mpsc::UnboundedSender<ProcessEvent>,
    update: RecentProjectsUpdate,
) {
    spawn_recent_update_with_config(runtime, process_events, update, None);
}

/// Runs `update` on the blocking pool using `config_dir_override` (if any) and reports
/// [`ProcessEvent::RecentProjects`].
pub fn spawn_recent_update_with_config(
    runtime: &Handle,
    process_events: &mpsc::UnboundedSender<ProcessEvent>,
    update: RecentProjectsUpdate,
    config_dir_override: Option<PathBuf>,
) {
    let process_events = process_events.clone();
    runtime.spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            let paths = crate::theme_watch::resolve_paths(config_dir_override.as_deref())
                .map_err(|err| err.to_string())?;
            apply_recent_update(paths, &update)
        })
        .await
        .unwrap_or_else(|err| Err(err.to_string()));
        drop(process_events.send(ProcessEvent::RecentProjects(result)));
    });
}

/// Installs the menu bar (with an empty `Recent Projects` list until the background load
/// finishes), its key bindings and the process-level command handlers targeting the active
/// [`WorkspaceShell`] window dynamically (`KOVA-054`).
pub fn install(cx: &mut App) {
    bind_menu_keys(cx);
    cx.set_menus(app_menus(&[]));

    cx.on_action(|_: &Quit, cx| cx.quit());

    cx.on_action(|_: &CheckForUpdates, cx| {
        crate::updater::trigger_interactive_check(cx);
    });

    cx.on_action(|_: &OpenProject, cx| {
        prompt_and_open_project(cx);
    });

    cx.on_action(|_: &OpenProjectInNewWindow, cx| {
        prompt_and_open_project_in_new_window(cx);
    });

    cx.on_action(|action: &OpenRecentProject, cx| {
        let path = action.path.clone();
        let preferred = cx.active_window().map(|w| w.window_id());
        // `Window::dispatch_action` holds the active window on GPUI's update stack; defer
        // until the stack unwinds so `open_project` can inspect and update windows safely.
        cx.defer(move |cx| open_project(path, preferred, cx));
    });

    cx.on_action(|_: &ClearRecentProjects, cx| {
        let (runtime, process_tx, config_dir) = {
            let host = cx.global::<AppHostState>();
            (
                host.runtime.clone(),
                host.process_tx.clone(),
                host.config_dir_override.clone(),
            )
        };
        spawn_recent_update_with_config(
            &runtime,
            &process_tx,
            RecentProjectsUpdate::Clear,
            config_dir,
        );
    });

    cx.on_action(|_: &OpenFile, cx| {
        prompt_and_open_file(cx);
    });
}

/// Rebuilds the menu bar from the latest `Recent Projects` entries (first
/// [`MAX_RECENT_PROJECTS_IN_MENU`] only).
pub fn refresh_menus(recent: &[RecentProject], cx: &mut App) {
    cx.set_menus(app_menus(menu_slice(recent)));
}

/// The part of `recent` listed in the native `File → Recent Projects` submenu.
#[must_use]
pub fn menu_slice(recent: &[RecentProject]) -> &[RecentProject] {
    &recent[..recent.len().min(MAX_RECENT_PROJECTS_IN_MENU)]
}

/// Stores `recent` for windows opened later, rebuilds the menu bar and pushes the list to the
/// titlebar dropdown of every open window (`KOVA-065`).
pub fn broadcast_recent_projects(recent: Vec<RecentProject>, cx: &mut App) {
    refresh_menus(&recent, cx);
    crate::prune_closed_windows(cx);
    let windows: Vec<WindowHandle<WorkspaceShell>> = cx
        .global::<AppHostState>()
        .registry
        .slots()
        .iter()
        .map(|slot| slot.window)
        .collect();
    for window in windows {
        let list = recent.clone();
        drop(window.update(cx, |shell, _, cx| shell.set_recent_projects(list, cx)));
    }
    cx.global_mut::<AppHostState>().recent_projects = recent;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MenuOpenProjectRoute<W> {
    MissingDirectory { target_window: Option<W> },
    ActivateExisting { existing: W },
    UpdateTargetWindow { target_window: W },
    OpenNewWindow,
}

pub(crate) fn plan_menu_open_project<Id: Copy + Eq, W: Copy>(
    root_is_dir: bool,
    target_window: Option<(Id, W)>,
    existing_window: Option<(Id, W)>,
) -> MenuOpenProjectRoute<W> {
    if !root_is_dir {
        return MenuOpenProjectRoute::MissingDirectory {
            target_window: target_window.map(|(_, w)| w),
        };
    }
    if let Some((existing_id, existing)) = existing_window
        && target_window.is_none_or(|(target_id, _)| target_id != existing_id)
    {
        return MenuOpenProjectRoute::ActivateExisting { existing };
    }
    match target_window {
        Some((_, window)) => MenuOpenProjectRoute::UpdateTargetWindow {
            target_window: window,
        },
        None => MenuOpenProjectRoute::OpenNewWindow,
    }
}

/// Routes a project open request for `root` across open windows (`KOVA-054`).
pub fn open_project(root: PathBuf, preferred_window: Option<WindowId>, cx: &mut App) {
    crate::prune_closed_windows(cx);
    let preferred = preferred_window.and_then(|id| {
        cx.global::<AppHostState>()
            .registry
            .slot_for(id)
            .map(|slot| slot.window)
    });
    let target_window = preferred.or_else(|| crate::resolve_target_window(cx).map(|(w, _)| w));
    let (runtime, process_tx, config_dir) = {
        let host = cx.global::<AppHostState>();
        (
            host.runtime.clone(),
            host.process_tx.clone(),
            host.config_dir_override.clone(),
        )
    };
    let root_is_dir = root.is_dir();
    let existing_window = root_is_dir
        .then(|| crate::find_window_by_project_root(&root, cx))
        .flatten();

    match plan_menu_open_project(
        root_is_dir,
        target_window.map(|w| (w.window_id(), w)),
        existing_window.map(|w| (w.window_id(), w)),
    ) {
        MenuOpenProjectRoute::MissingDirectory { target_window } => {
            spawn_recent_update_with_config(
                &runtime,
                &process_tx,
                RecentProjectsUpdate::Remove(root.clone()),
                config_dir,
            );
            if let Some(window) = target_window
                && let Err(err) = window.update(cx, |shell, window, cx| {
                    shell.request_open_project(root, window, cx);
                })
            {
                crate::write_stderr(&format!(
                    "failed to update window for missing project: {err}"
                ));
            }
        }
        MenuOpenProjectRoute::ActivateExisting { existing } => {
            if let Err(err) = existing.update(cx, |_, window, _| window.activate_window()) {
                crate::write_stderr(&format!("failed to activate project window: {err}"));
            }
            spawn_recent_update_with_config(
                &runtime,
                &process_tx,
                RecentProjectsUpdate::Record(root),
                config_dir,
            );
        }
        MenuOpenProjectRoute::UpdateTargetWindow { target_window } => {
            match target_window.update(cx, |shell, window, cx| {
                shell.request_open_project(root, window, cx);
                shell.project().root_owned()
            }) {
                Ok(updated_root) => {
                    cx.global_mut::<AppHostState>()
                        .registry
                        .set_project_root(target_window.window_id(), updated_root);
                }
                Err(err) => {
                    crate::write_stderr(&format!("failed to open project in target window: {err}"));
                }
            }
        }
        MenuOpenProjectRoute::OpenNewWindow => {
            if crate::open_workspace_window(Some(root.clone()), cx).is_ok() {
                spawn_recent_update_with_config(
                    &runtime,
                    &process_tx,
                    RecentProjectsUpdate::Record(root),
                    config_dir,
                );
            }
        }
    }
}

/// Shows the native directory picker (`NSOpenPanel` on macOS) and opens the choice.
fn prompt_and_open_project(cx: &mut App) {
    let preferred_window = crate::resolve_target_window(cx).map(|(w, _)| w);
    let preferred_id = preferred_window.map(|w| w.window_id());
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Open Project".into()),
    });
    cx.spawn(async move |cx| {
        let outcome = picker_outcome(picked.await);
        cx.update(|cx| {
            let notice_window =
                preferred_window.or_else(|| crate::resolve_target_window(cx).map(|(w, _)| w));
            let Some(root) = first_picked_in_app(notice_window, outcome, cx) else {
                return;
            };
            open_project(root, preferred_id, cx);
        })
        .ok();
    })
    .detach();
}

/// Shows the native directory picker and opens the choice in a new window (`KOVA-065`).
fn prompt_and_open_project_in_new_window(cx: &mut App) {
    let preferred_window = crate::resolve_target_window(cx).map(|(w, _)| w);
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Open in New Window".into()),
    });
    cx.spawn(async move |cx| {
        let outcome = picker_outcome(picked.await);
        cx.update(|cx| {
            let notice_window =
                preferred_window.or_else(|| crate::resolve_target_window(cx).map(|(w, _)| w));
            let Some(root) = first_picked_in_app(notice_window, outcome, cx) else {
                return;
            };
            crate::handle_project_host_command(
                kova_ui::ProjectHostCommand::OpenNewWindow(root),
                cx,
            );
        })
        .ok();
    })
    .detach();
}

/// Shows the native file picker and loads the choice into the active window off-thread.
fn prompt_and_open_file(cx: &mut App) {
    let target = crate::resolve_target_window(cx);
    let runtime = cx.global::<AppHostState>().runtime.clone();
    let Some((window, events)) = target else {
        return;
    };
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Open".into()),
    });
    cx.spawn(async move |cx| {
        let outcome = picker_outcome(picked.await);
        let path = cx
            .update(|cx| first_picked_in_app(Some(window), outcome, cx))
            .ok()
            .flatten();
        let Some(path) = path else {
            return;
        };
        runtime.spawn(async move {
            let result = crate::io::load_file_for_editor(&path).await;
            let target = FileTarget {
                path,
                line: None,
                column: None,
            };
            drop(events.send(AppEvent::FileLoaded { target, result }));
        });
    })
    .detach();
}

/// Outcome of a native picker: `None` when the picker was dropped, `Err` when it failed.
type PickerResult = Option<Result<Option<Vec<PathBuf>>, String>>;

/// Flattens the `prompt_for_paths` channel result.
fn picker_outcome<E: std::fmt::Display, C>(
    received: Result<Result<Option<Vec<PathBuf>>, E>, C>,
) -> PickerResult {
    received
        .ok()
        .map(|result| result.map_err(|err| err.to_string()))
}

/// First path of a picker result; a picker error is shown in `window`'s status bar.
fn first_picked_in_app(
    window: Option<WindowHandle<WorkspaceShell>>,
    picked: PickerResult,
    cx: &mut App,
) -> Option<PathBuf> {
    match picked {
        Some(Ok(Some(paths))) => paths.into_iter().next(),
        Some(Err(err)) => {
            if let Some(window) = window {
                drop(window.update(cx, |shell, _, cx| {
                    shell.set_notice(
                        StatusKind::Error,
                        format!("Cannot show the file picker: {err}"),
                        cx,
                    );
                }));
            }
            None
        }
        Some(Ok(None)) | None => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "test harness: failures must abort the test with context"
    )]

    use kova_config::KovaPaths;
    use tempfile::TempDir;

    use kova_core::{MAX_RECENT_PROJECTS_IN_MENU, RecentProject};

    use super::{
        MenuOpenProjectRoute, RecentProjectsUpdate, apply_recent_update, menu_slice,
        plan_menu_open_project,
    };

    fn paths(temp: &TempDir) -> KovaPaths {
        KovaPaths::from_roots(
            temp.path().join("config"),
            temp.path().join("data"),
            temp.path().join("cache"),
        )
        .expect("absolute")
    }

    #[test]
    fn updates_drive_the_menu_entries() {
        let temp = TempDir::new().expect("tempdir");
        let orders = temp.path().join("orders");
        std::fs::create_dir(&orders).expect("dir");
        let orders = orders.canonicalize().expect("canonical");

        assert_eq!(
            apply_recent_update(paths(&temp), &RecentProjectsUpdate::Load)
                .expect("load")
                .len(),
            0
        );
        let entries =
            apply_recent_update(paths(&temp), &RecentProjectsUpdate::Record(orders.clone()))
                .expect("record");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].root, orders);

        let entries = apply_recent_update(paths(&temp), &RecentProjectsUpdate::Load).expect("load");
        assert_eq!(entries[0].name, "orders");

        let entries = apply_recent_update(paths(&temp), &RecentProjectsUpdate::Remove(orders))
            .expect("remove");
        assert_eq!(entries.len(), 0);

        let other = temp.path().join("billing");
        std::fs::create_dir(&other).expect("dir");
        apply_recent_update(paths(&temp), &RecentProjectsUpdate::Record(other)).expect("record");
        assert_eq!(
            apply_recent_update(paths(&temp), &RecentProjectsUpdate::Clear)
                .expect("clear")
                .len(),
            0
        );
    }

    #[test]
    fn full_list_reaches_the_dropdown_and_menu_is_truncated() {
        let temp = TempDir::new().expect("tempdir");
        let total = MAX_RECENT_PROJECTS_IN_MENU + 3;
        for i in 0..total {
            let dir = temp.path().join(format!("p{i}"));
            std::fs::create_dir(&dir).expect("dir");
            apply_recent_update(paths(&temp), &RecentProjectsUpdate::Record(dir)).expect("record");
        }
        let entries = apply_recent_update(paths(&temp), &RecentProjectsUpdate::Load).expect("load");
        assert_eq!(entries.len(), total);
        assert_eq!(menu_slice(&entries).len(), MAX_RECENT_PROJECTS_IN_MENU);
        let few: Vec<RecentProject> = entries.into_iter().take(2).collect();
        assert_eq!(menu_slice(&few).len(), 2);
    }

    #[test]
    fn recording_a_missing_directory_fails() {
        let temp = TempDir::new().expect("tempdir");
        let missing = temp.path().join("missing");
        assert!(apply_recent_update(paths(&temp), &RecentProjectsUpdate::Record(missing)).is_err());
    }

    #[test]
    fn plan_menu_open_project_routes_all_cases() {
        // Missing directory removes entry and notifies target window if any.
        assert_eq!(
            plan_menu_open_project(false, Some((1_u64, "w1")), Some((2_u64, "w2"))),
            MenuOpenProjectRoute::MissingDirectory {
                target_window: Some("w1")
            }
        );
        assert_eq!(
            plan_menu_open_project::<u64, &str>(false, None, None),
            MenuOpenProjectRoute::MissingDirectory {
                target_window: None
            }
        );

        // Open in another window -> activate that window instead of replacing target window.
        assert_eq!(
            plan_menu_open_project(true, Some((1_u64, "w1")), Some((2_u64, "w2"))),
            MenuOpenProjectRoute::ActivateExisting { existing: "w2" }
        );
        assert_eq!(
            plan_menu_open_project(true, None, Some((2_u64, "w2"))),
            MenuOpenProjectRoute::ActivateExisting { existing: "w2" }
        );

        // Already open in the current target window -> route to target window (`request_open_project`).
        assert_eq!(
            plan_menu_open_project(true, Some((1_u64, "w1")), Some((1_u64, "w1"))),
            MenuOpenProjectRoute::UpdateTargetWindow {
                target_window: "w1"
            }
        );

        // Different project with an open window -> route to target window.
        assert_eq!(
            plan_menu_open_project(true, Some((1_u64, "w1")), None),
            MenuOpenProjectRoute::UpdateTargetWindow {
                target_window: "w1"
            }
        );

        // No open windows -> open a new workspace window.
        assert_eq!(
            plan_menu_open_project::<u64, &str>(true, None, None),
            MenuOpenProjectRoute::OpenNewWindow
        );
    }
}
