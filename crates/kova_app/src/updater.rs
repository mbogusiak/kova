//! Process-wide self-update controller bridging `kova_toolchain::updater` and `kova_ui` (`KOVA-072`).
//!
//! Coordinates deduplicated background/manual update checks, throttled download progress
//! reporting (`>= 64 KiB` or `>= 50 ms`), mandatory SHA-256 verification & atomic replacement,
//! post-first-frame startup auto-checks, and `Restart to Update` relaunching.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{App, WindowHandle};
use kova_config::{KovaSettings, SettingsDocument};
use kova_toolchain::updater::{
    AvailableUpdate, ENV_DISABLE_AUTO_UPDATE, InstallTarget, UpdateCheckResult, UpdateError,
    UpdateProgress, Updater, UpdaterConfig, spawn_relaunch,
};
use kova_ui::settings::SettingsSource;
use kova_ui::{UpdateFailureKind, UpdateHostCommand, UpdateUiState, WorkspaceShell};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::{AppHostState, ProcessEvent, env_flag_enabled};

/// Minimum byte delta between throttled `Downloading` UI progress events (`64 KiB`).
pub const DOWNLOAD_PROGRESS_MIN_BYTES: u64 = 64 * 1024;

/// Minimum elapsed time between throttled `Downloading` UI progress events (`50 ms`).
pub const DOWNLOAD_PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(50);

/// Messages sent from background Tokio self-update tasks to the GPUI process loop.
#[derive(Debug)]
pub enum UpdateWorkerEvent {
    /// Completed `Updater::check_for_updates` for `op_id`.
    CheckFinished {
        /// Operation token matching [`UpdateController::active_op_id`].
        op_id: u64,
        /// Check outcome.
        result: Result<UpdateCheckResult, UpdateError>,
    },
    /// Throttled progress step emitted during `Updater::download_and_install`.
    Progress {
        /// Operation token matching [`UpdateController::active_op_id`].
        op_id: u64,
        /// Target release version string.
        version: String,
        /// Current phase / byte progress.
        progress: UpdateProgress,
    },
    /// Completed `Updater::download_and_install` for `op_id`.
    InstallFinished {
        /// Operation token matching [`UpdateController::active_op_id`].
        op_id: u64,
        /// Target release version string.
        version: String,
        /// Replaced installation target on success, or error.
        result: Result<InstallTarget, UpdateError>,
    },
}

/// Decision produced by [`UpdateController::plan_check`].
#[derive(Debug)]
pub enum CheckDispatchPlan {
    /// An update flow is already active or waiting for restart; surface the modal without
    /// spawning a duplicate network check.
    OpenExistingModal,
    /// Spawn a new `Updater::check_for_updates` task with `op_id` and `cancel_flag`.
    SpawnCheck {
        /// Monotonic operation token.
        op_id: u64,
        /// Shared cancellation flag for this operation.
        cancel_flag: Arc<AtomicBool>,
    },
}

/// Process-wide self-update state machine owned by [`AppHostState`].
#[derive(Debug, Default)]
pub struct UpdateController {
    ui_state: UpdateUiState,
    available: Option<AvailableUpdate>,
    installed_target: Option<InstallTarget>,
    in_flight: bool,
    interactive_pending: bool,
    cancel_flag: Option<Arc<AtomicBool>>,
    startup_check_done: bool,
    active_op_id: u64,
}

impl UpdateController {
    /// Creates an idle [`UpdateController`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current UI state snapshot (seeded into newly opened workspace windows).
    #[must_use]
    pub const fn ui_state(&self) -> &UpdateUiState {
        &self.ui_state
    }

    /// Whether a check or download/install task is currently in flight.
    #[must_use]
    pub const fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    /// Whether the one-shot startup auto-check gate has already executed.
    #[must_use]
    pub const fn startup_check_done(&self) -> bool {
        self.startup_check_done
    }

    /// Plans a check request, deduplicating in-flight checks and preserving active downloads.
    pub fn plan_check(&mut self, interactive: bool) -> CheckDispatchPlan {
        if self.in_flight {
            if interactive {
                self.interactive_pending = true;
                if matches!(self.ui_state, UpdateUiState::Idle) {
                    self.ui_state = UpdateUiState::Checking;
                }
            }
            return CheckDispatchPlan::OpenExistingModal;
        }
        if matches!(self.ui_state, UpdateUiState::ReadyToRestart { .. }) {
            return CheckDispatchPlan::OpenExistingModal;
        }

        self.active_op_id = self.active_op_id.wrapping_add(1);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.in_flight = true;
        self.interactive_pending = interactive;
        self.cancel_flag = Some(Arc::clone(&cancel_flag));
        if interactive {
            self.ui_state = UpdateUiState::Checking;
        }
        CheckDispatchPlan::SpawnCheck {
            op_id: self.active_op_id,
            cancel_flag,
        }
    }

    /// Plans downloading and installing the currently available update, if idle.
    pub fn plan_install(&mut self) -> Option<(u64, AvailableUpdate, Arc<AtomicBool>)> {
        if self.in_flight {
            return None;
        }
        let available = self.available.clone()?;
        self.active_op_id = self.active_op_id.wrapping_add(1);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.in_flight = true;
        self.interactive_pending = true;
        self.cancel_flag = Some(Arc::clone(&cancel_flag));
        self.ui_state = UpdateUiState::Downloading {
            version: available.latest_version.to_string(),
            downloaded_bytes: 0,
            total_bytes: Some(available.artifact.size),
        };
        Some((self.active_op_id, available, cancel_flag))
    }

    /// Cancels an active check or download (ignored once atomic `Installing` begins).
    pub fn cancel_in_flight(&mut self) -> bool {
        if !self.in_flight || matches!(self.ui_state, UpdateUiState::Installing { .. }) {
            return false;
        }
        if let Some(flag) = self.cancel_flag.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.active_op_id = self.active_op_id.wrapping_add(1);
        self.in_flight = false;
        self.interactive_pending = false;
        self.ui_state = UpdateUiState::Idle;
        true
    }

    /// Applies a finished update check from a worker task, returning `(state, open_modal)` when UI
    /// windows should be updated.
    pub fn on_check_finished(
        &mut self,
        op_id: u64,
        result: Result<UpdateCheckResult, UpdateError>,
    ) -> Option<(UpdateUiState, bool)> {
        if op_id != self.active_op_id {
            return None;
        }
        self.in_flight = false;
        self.cancel_flag = None;
        let interactive = self.interactive_pending;
        self.interactive_pending = false;

        match result {
            Ok(UpdateCheckResult::UpToDate { current, latest }) => {
                self.available = None;
                if interactive {
                    let state = UpdateUiState::UpToDate {
                        current: current.to_string(),
                        latest: latest.to_string(),
                    };
                    self.ui_state = state.clone();
                    Some((state, true))
                } else {
                    self.ui_state = UpdateUiState::Idle;
                    None
                }
            }
            Ok(UpdateCheckResult::UpdateAvailable(update)) => {
                let state = available_to_ui_state(&update);
                self.available = Some(update);
                self.ui_state = state.clone();
                Some((state, interactive))
            }
            Err(UpdateError::Cancelled) => {
                self.ui_state = UpdateUiState::Idle;
                Some((UpdateUiState::Idle, false))
            }
            Err(err) => {
                if interactive {
                    let (kind, message, detail) = map_update_error(&err);
                    let state = UpdateUiState::Failed {
                        kind,
                        message,
                        detail,
                    };
                    self.ui_state = state.clone();
                    Some((state, true))
                } else {
                    // Silent background auto-check stays quiet on network or unsupported errors.
                    self.ui_state = UpdateUiState::Idle;
                    None
                }
            }
        }
    }

    /// Applies a worker progress update, returning the new [`UpdateUiState`] when `op_id` matches.
    pub fn on_progress(
        &mut self,
        op_id: u64,
        version: String,
        progress: UpdateProgress,
    ) -> Option<UpdateUiState> {
        if op_id != self.active_op_id {
            return None;
        }
        let state = match progress {
            UpdateProgress::Downloading {
                downloaded_bytes,
                total_bytes,
            } => UpdateUiState::Downloading {
                version,
                downloaded_bytes,
                total_bytes,
            },
            UpdateProgress::VerifyingChecksum => UpdateUiState::Verifying { version },
            UpdateProgress::Extracting | UpdateProgress::Installing => {
                UpdateUiState::Installing { version }
            }
            UpdateProgress::ReadyToRestart => UpdateUiState::ReadyToRestart { version },
        };
        self.ui_state = state.clone();
        Some(state)
    }

    /// Applies a finished install task, returning `(state, open_modal)` when UI should update.
    pub fn on_install_finished(
        &mut self,
        op_id: u64,
        version: String,
        result: Result<InstallTarget, UpdateError>,
    ) -> Option<(UpdateUiState, bool)> {
        if op_id != self.active_op_id {
            return None;
        }
        self.in_flight = false;
        self.cancel_flag = None;
        self.interactive_pending = false;

        match result {
            Ok(target) => {
                self.installed_target = Some(target);
                self.available = None;
                let state = UpdateUiState::ReadyToRestart { version };
                self.ui_state = state.clone();
                Some((state, false))
            }
            Err(UpdateError::Cancelled) => {
                self.ui_state = UpdateUiState::Idle;
                Some((UpdateUiState::Idle, false))
            }
            Err(err) => {
                let (kind, message, detail) = map_update_error(&err);
                let state = UpdateUiState::Failed {
                    kind,
                    message,
                    detail,
                };
                self.ui_state = state.clone();
                Some((state, true))
            }
        }
    }
}

/// Rate limiter throttling `Downloading` progress events to `>= 64 KiB` or `>= 50 ms`.
#[derive(Debug, Default)]
pub struct DownloadProgressThrottle {
    last_bytes: Option<u64>,
    last_at: Option<Instant>,
}

impl DownloadProgressThrottle {
    /// Creates an empty throttle state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_bytes: None,
            last_at: None,
        }
    }

    /// Returns `true` when this `Downloading` event should be forwarded to the UI thread.
    ///
    /// Always delivers the start (`last_bytes.is_none()`) and completion (`downloaded >= total`),
    /// and otherwise emits at most once per `64 KiB` or `50 ms`.
    pub fn should_emit(
        &mut self,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        now: Instant,
    ) -> bool {
        let is_start = self.last_bytes.is_none();
        let is_complete = total_bytes.is_some_and(|total| downloaded_bytes >= total);
        let enough_bytes = self.last_bytes.is_some_and(|prev| {
            downloaded_bytes.saturating_sub(prev) >= DOWNLOAD_PROGRESS_MIN_BYTES
        });
        let enough_time = self
            .last_at
            .is_some_and(|prev| now.duration_since(prev) >= DOWNLOAD_PROGRESS_MIN_INTERVAL);

        if is_start || is_complete || enough_bytes || enough_time {
            self.last_bytes = Some(downloaded_bytes);
            self.last_at = Some(now);
            true
        } else {
            false
        }
    }
}

/// Returns `true` when post-first-frame startup auto-check is permitted.
#[must_use]
pub const fn should_start_auto_check(
    settings: &KovaSettings,
    exit_after_first_frame: bool,
    disable_env: bool,
    already_done: bool,
) -> bool {
    !already_done && !exit_after_first_frame && settings.updates.auto_check_updates && !disable_env
}

/// Parses [`KovaSettings`] from a [`SettingsSource`] snapshot (falling back to defaults when
/// `settings.toml` is absent or unreadable).
#[must_use]
pub fn settings_from_source(source: &SettingsSource) -> KovaSettings {
    source
        .contents
        .as_deref()
        .and_then(|toml| SettingsDocument::from_toml_str(toml).ok())
        .map(|doc| doc.settings().clone())
        .unwrap_or_default()
}

/// Converts [`AvailableUpdate`] into the UI-facing [`UpdateUiState::Available`].
#[must_use]
pub fn available_to_ui_state(update: &AvailableUpdate) -> UpdateUiState {
    UpdateUiState::Available {
        current: update.current_version.to_string(),
        latest: update.latest_version.to_string(),
        release_date: update.release_date.clone(),
        artifact_name: update.artifact.name.clone(),
        artifact_size: update.artifact.size,
        sha256_prefix: update.artifact.sha256.chars().take(12).collect(),
    }
}

/// Maps a headless [`UpdateError`] into a UI [`UpdateFailureKind`], headline, and detail.
#[must_use]
pub fn map_update_error(err: &UpdateError) -> (UpdateFailureKind, String, Option<String>) {
    match err {
        UpdateError::Network { url, reason } => (
            UpdateFailureKind::Network,
            "Unable to reach the update server.".to_owned(),
            Some(format!("{url}: {reason}")),
        ),
        UpdateError::ChecksumMismatch {
            artifact,
            expected,
            actual,
        } => (
            UpdateFailureKind::ChecksumMismatch,
            format!("Security verification failed for `{artifact}`."),
            Some(format!(
                "SHA-256 mismatch: expected {expected}, got {actual}"
            )),
        ),
        UpdateError::PermissionDenied { path, hint } => (
            UpdateFailureKind::PermissionDenied,
            format!("Permission denied updating `{}`.", path.display()),
            Some(hint.clone()),
        ),
        UpdateError::UnsupportedPlatform { os, arch } => (
            UpdateFailureKind::UnsupportedPlatform,
            format!("Automatic updates are not available for {os}/{arch}."),
            None,
        ),
        other => (UpdateFailureKind::Other, other.to_string(), None),
    }
}

/// Triggers an interactive check from the native `Kova → Check for Updates…` menu handler.
pub fn trigger_interactive_check(cx: &mut App) {
    handle_update_command(UpdateHostCommand::CheckNow { interactive: true }, cx);
}

/// Evaluates and starts the one-shot post-first-frame startup auto-check when permitted.
pub fn maybe_start_auto_check(settings: &KovaSettings, cx: &mut App) {
    let (already_done, exit_after_first_frame) = {
        let host = cx.global::<AppHostState>();
        (
            host.update_controller.startup_check_done,
            host.exit_after_first_frame,
        )
    };
    let disable_env = env_flag_enabled(ENV_DISABLE_AUTO_UPDATE);
    cx.global_mut::<AppHostState>()
        .update_controller
        .startup_check_done = true;

    if should_start_auto_check(settings, exit_after_first_frame, disable_env, already_done) {
        handle_update_command(UpdateHostCommand::CheckNow { interactive: false }, cx);
    }
}

/// Handles one [`UpdateHostCommand`] sent by a [`WorkspaceShell`] or global menu handler.
pub fn handle_update_command(command: UpdateHostCommand, cx: &mut App) {
    match command {
        UpdateHostCommand::CheckNow { interactive } => {
            let (plan, current_state, runtime, process_tx) = {
                let host = cx.global_mut::<AppHostState>();
                let plan = host.update_controller.plan_check(interactive);
                let state = host.update_controller.ui_state().clone();
                (plan, state, host.runtime.clone(), host.process_tx.clone())
            };
            match plan {
                CheckDispatchPlan::OpenExistingModal => {
                    if interactive {
                        broadcast_update_state(&current_state, true, cx);
                    }
                }
                CheckDispatchPlan::SpawnCheck { op_id, cancel_flag } => {
                    if interactive {
                        broadcast_update_state(&current_state, true, cx);
                    }
                    spawn_check_task(&runtime, &process_tx, op_id, cancel_flag);
                }
            }
        }
        UpdateHostCommand::StartInstall => {
            let (planned, runtime, process_tx) = {
                let host = cx.global_mut::<AppHostState>();
                let planned = host.update_controller.plan_install();
                (planned, host.runtime.clone(), host.process_tx.clone())
            };
            if let Some((op_id, update, cancel_flag)) = planned {
                let initial = cx
                    .global::<AppHostState>()
                    .update_controller
                    .ui_state()
                    .clone();
                broadcast_update_state(&initial, false, cx);
                spawn_install_task(&runtime, &process_tx, op_id, update, cancel_flag);
            }
        }
        UpdateHostCommand::Cancel => {
            let cancelled = cx
                .global_mut::<AppHostState>()
                .update_controller
                .cancel_in_flight();
            if cancelled {
                broadcast_update_state(&UpdateUiState::Idle, false, cx);
            }
        }
        UpdateHostCommand::RestartToUpdate => {
            restart_to_updated_app(cx);
        }
    }
}

/// Processes a background [`UpdateWorkerEvent`] on the GPUI thread and updates all windows.
pub fn handle_worker_event(event: UpdateWorkerEvent, cx: &mut App) {
    match event {
        UpdateWorkerEvent::CheckFinished { op_id, result } => {
            let outcome = cx
                .global_mut::<AppHostState>()
                .update_controller
                .on_check_finished(op_id, result);
            if let Some((state, open_modal)) = outcome {
                broadcast_update_state(&state, open_modal, cx);
            }
        }
        UpdateWorkerEvent::Progress {
            op_id,
            version,
            progress,
        } => {
            let next = cx
                .global_mut::<AppHostState>()
                .update_controller
                .on_progress(op_id, version, progress);
            if let Some(state) = next {
                broadcast_update_state(&state, false, cx);
            }
        }
        UpdateWorkerEvent::InstallFinished {
            op_id,
            version,
            result,
        } => {
            let outcome = cx
                .global_mut::<AppHostState>()
                .update_controller
                .on_install_finished(op_id, version, result);
            if let Some((state, open_modal)) = outcome {
                broadcast_update_state(&state, open_modal, cx);
            }
        }
    }
}

/// Broadcasts `state` to all open [`WorkspaceShell`] windows, optionally opening the modal on the
/// active/target window.
pub fn broadcast_update_state(state: &UpdateUiState, open_modal_on_target: bool, cx: &mut App) {
    crate::prune_closed_windows(cx);
    let target_id = if open_modal_on_target {
        crate::resolve_target_window(cx).map(|(w, _)| w.window_id())
    } else {
        None
    };
    let windows: Vec<WindowHandle<WorkspaceShell>> = cx
        .global::<AppHostState>()
        .registry
        .slots()
        .iter()
        .map(|slot| slot.window)
        .collect();
    for window in windows {
        let should_open = target_id == Some(window.window_id());
        let cloned = state.clone();
        drop(window.update(cx, |shell, _, cx| {
            shell.apply_update_state(cloned, should_open, cx);
        }));
    }
}

fn spawn_check_task(
    runtime: &Handle,
    process_tx: &mpsc::UnboundedSender<ProcessEvent>,
    op_id: u64,
    cancel_flag: Arc<AtomicBool>,
) {
    let tx = process_tx.clone();
    runtime.spawn(async move {
        let result = async {
            let config = UpdaterConfig::from_env()?;
            let updater = Updater::with_reqwest(config, cancel_flag)?;
            updater.check_for_updates().await
        }
        .await;
        drop(tx.send(ProcessEvent::UpdateWorker(
            UpdateWorkerEvent::CheckFinished { op_id, result },
        )));
    });
}

fn spawn_install_task(
    runtime: &Handle,
    process_tx: &mpsc::UnboundedSender<ProcessEvent>,
    op_id: u64,
    update: AvailableUpdate,
    cancel_flag: Arc<AtomicBool>,
) {
    let tx = process_tx.clone();
    let version = update.latest_version.to_string();
    runtime.spawn(async move {
        let throttle = Arc::new(Mutex::new(DownloadProgressThrottle::new()));
        let progress_tx = tx.clone();
        let progress_version = version.clone();
        let cb = Arc::new(move |progress: UpdateProgress| {
            let emit = match progress {
                UpdateProgress::Downloading {
                    downloaded_bytes,
                    total_bytes,
                } => throttle.lock().is_ok_and(|mut t| {
                    t.should_emit(downloaded_bytes, total_bytes, Instant::now())
                }),
                UpdateProgress::VerifyingChecksum
                | UpdateProgress::Extracting
                | UpdateProgress::Installing
                | UpdateProgress::ReadyToRestart => true,
            };
            if emit {
                drop(
                    progress_tx.send(ProcessEvent::UpdateWorker(UpdateWorkerEvent::Progress {
                        op_id,
                        version: progress_version.clone(),
                        progress,
                    })),
                );
            }
        });

        let result = async {
            let config = UpdaterConfig::from_env()?;
            let target = InstallTarget::detect()?;
            let updater = Updater::with_reqwest(config, Arc::clone(&cancel_flag))?;
            updater
                .download_and_install(&update, &target, &cancel_flag, Some(cb))
                .await?;
            Ok(target)
        }
        .await;

        drop(tx.send(ProcessEvent::UpdateWorker(
            UpdateWorkerEvent::InstallFinished {
                op_id,
                version,
                result,
            },
        )));
    });
}

fn restart_to_updated_app(cx: &mut App) {
    let target = cx
        .global::<AppHostState>()
        .update_controller
        .installed_target
        .clone()
        .map_or_else(InstallTarget::detect, Ok);

    let project_root = crate::resolve_target_window(cx).and_then(|(window, _)| {
        window
            .read_with(cx, |shell, _| shell.project().root_owned())
            .ok()
            .flatten()
    });

    match target.and_then(|t| spawn_relaunch(&t, project_root.as_deref())) {
        Ok(()) => cx.quit(),
        Err(err) => {
            let state = UpdateUiState::Failed {
                kind: UpdateFailureKind::Other,
                message: format!("Update installed, please restart Kova manually: {err}"),
                detail: None,
            };
            cx.global_mut::<AppHostState>().update_controller.ui_state = state.clone();
            broadcast_update_state(&state, true, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use kova_config::KovaSettings;
    use kova_toolchain::download::ArchiveFormat;
    use kova_toolchain::updater::{
        AvailableUpdate, ReleaseArtifact, SemVer, UpdateCheckResult, UpdateError, UpdateProgress,
    };
    use kova_ui::{UpdateFailureKind, UpdateUiState};

    use super::{
        CheckDispatchPlan, DOWNLOAD_PROGRESS_MIN_BYTES, DOWNLOAD_PROGRESS_MIN_INTERVAL,
        DownloadProgressThrottle, UpdateController, should_start_auto_check,
    };

    fn sample_available() -> AvailableUpdate {
        AvailableUpdate {
            current_version: SemVer::parse("0.1.0").expect("semver"),
            latest_version: SemVer::parse("0.2.0").expect("semver"),
            release_date: Some("2026-12-01T12:00:00Z".to_owned()),
            artifact: ReleaseArtifact {
                name: "kova-0.2.0-macos-arm64.zip".to_owned(),
                size: 1_000_000,
                sha256: "a".repeat(64),
                url: "https://example.com/kova-0.2.0-macos-arm64.zip".to_owned(),
                format: ArchiveFormat::Zip,
            },
        }
    }

    #[test]
    fn startup_auto_check_respects_probe_env_and_settings() {
        let mut settings = KovaSettings::default();
        assert!(should_start_auto_check(&settings, false, false, false));
        assert!(!should_start_auto_check(&settings, true, false, false));
        assert!(!should_start_auto_check(&settings, false, true, false));
        assert!(!should_start_auto_check(&settings, false, false, true));

        settings.updates.auto_check_updates = false;
        assert!(!should_start_auto_check(&settings, false, false, false));
    }

    #[test]
    fn manual_and_silent_checks_deduplicate_and_upgrade_interactive_state() {
        let mut ctrl = UpdateController::new();
        let CheckDispatchPlan::SpawnCheck { op_id, .. } = ctrl.plan_check(false) else {
            panic!("expected SpawnCheck");
        };
        assert!(ctrl.is_in_flight());
        // Silent check does not show Checking in UI until user manually opens it.
        assert_eq!(ctrl.ui_state(), &UpdateUiState::Idle);

        // Second check while in-flight deduplicates and upgrades to interactive.
        assert!(matches!(
            ctrl.plan_check(true),
            CheckDispatchPlan::OpenExistingModal
        ));
        assert_eq!(ctrl.ui_state(), &UpdateUiState::Checking);

        // Stale op_id is ignored.
        assert!(
            ctrl.on_check_finished(
                op_id.wrapping_add(1),
                Ok(UpdateCheckResult::UpdateAvailable(sample_available()))
            )
            .is_none()
        );
        assert!(ctrl.is_in_flight());

        // Matching op_id delivers Available and requests opening modal (because upgraded).
        let (state, open_modal) = ctrl
            .on_check_finished(
                op_id,
                Ok(UpdateCheckResult::UpdateAvailable(sample_available())),
            )
            .expect("delivered");
        assert!(open_modal);
        assert!(matches!(state, UpdateUiState::Available { latest, .. } if latest == "0.2.0"));
        assert!(!ctrl.is_in_flight());
    }

    #[test]
    fn silent_check_is_quiet_on_up_to_date_and_network_error() {
        let mut ctrl = UpdateController::new();
        let CheckDispatchPlan::SpawnCheck { op_id, .. } = ctrl.plan_check(false) else {
            panic!("expected SpawnCheck");
        };
        assert!(
            ctrl.on_check_finished(
                op_id,
                Ok(UpdateCheckResult::UpToDate {
                    current: SemVer::parse("0.1.0").expect("v"),
                    latest: SemVer::parse("0.1.0").expect("v"),
                })
            )
            .is_none()
        );
        assert_eq!(ctrl.ui_state(), &UpdateUiState::Idle);

        let CheckDispatchPlan::SpawnCheck { op_id, .. } = ctrl.plan_check(false) else {
            panic!("expected SpawnCheck");
        };
        assert!(
            ctrl.on_check_finished(
                op_id,
                Err(UpdateError::Network {
                    url: "https://example.com".to_owned(),
                    reason: "offline".to_owned(),
                })
            )
            .is_none()
        );
        assert_eq!(ctrl.ui_state(), &UpdateUiState::Idle);
    }

    #[test]
    fn install_lifecycle_cancellation_and_error_mapping() {
        let mut ctrl = UpdateController::new();
        let CheckDispatchPlan::SpawnCheck { op_id, .. } = ctrl.plan_check(true) else {
            panic!("expected SpawnCheck");
        };
        ctrl.on_check_finished(
            op_id,
            Ok(UpdateCheckResult::UpdateAvailable(sample_available())),
        );

        let (install_op, _, cancel_flag) = ctrl.plan_install().expect("plan install");
        assert!(ctrl.plan_install().is_none(), "no duplicate install");

        // Cancellation works while Downloading, invalidates op_id, and sets cancel_flag.
        assert!(ctrl.cancel_in_flight());
        assert!(cancel_flag.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(ctrl.ui_state(), &UpdateUiState::Idle);
        assert!(
            ctrl.on_progress(
                install_op,
                "0.2.0".to_owned(),
                UpdateProgress::VerifyingChecksum
            )
            .is_none()
        );

        // Fresh check -> install -> Installing blocks cancellation -> ReadyToRestart.
        let CheckDispatchPlan::SpawnCheck { op_id, .. } = ctrl.plan_check(true) else {
            panic!("expected SpawnCheck");
        };
        ctrl.on_check_finished(
            op_id,
            Ok(UpdateCheckResult::UpdateAvailable(sample_available())),
        );
        let (install_op, _, _) = ctrl.plan_install().expect("plan install");
        ctrl.on_progress(install_op, "0.2.0".to_owned(), UpdateProgress::Installing);
        assert!(!ctrl.cancel_in_flight());

        let (state, open_modal) = ctrl
            .on_install_finished(
                install_op,
                "0.2.0".to_owned(),
                Err(UpdateError::ChecksumMismatch {
                    artifact: "kova.zip".to_owned(),
                    expected: "0".repeat(64),
                    actual: "1".repeat(64),
                }),
            )
            .expect("failure delivered");
        assert!(open_modal);
        assert!(matches!(
            state,
            UpdateUiState::Failed {
                kind: UpdateFailureKind::ChecksumMismatch,
                ..
            }
        ));

        // Successful install transitions to ReadyToRestart and blocks new checks.
        let CheckDispatchPlan::SpawnCheck { op_id, .. } = ctrl.plan_check(true) else {
            panic!("expected SpawnCheck");
        };
        ctrl.on_check_finished(
            op_id,
            Ok(UpdateCheckResult::UpdateAvailable(sample_available())),
        );
        let (install_op, _, _) = ctrl.plan_install().expect("plan install");
        let (state, _) = ctrl
            .on_install_finished(
                install_op,
                "0.2.0".to_owned(),
                Ok(kova_toolchain::updater::InstallTarget::LinuxBinary(
                    PathBuf::from("/tmp/kova"),
                )),
            )
            .expect("ready");
        assert_eq!(
            state,
            UpdateUiState::ReadyToRestart {
                version: "0.2.0".to_owned()
            }
        );
        assert!(matches!(
            ctrl.plan_check(true),
            CheckDispatchPlan::OpenExistingModal
        ));
    }

    #[test]
    fn download_progress_throttle_delivers_start_deltas_and_completion() {
        let mut throttle = DownloadProgressThrottle::new();
        let t0 = Instant::now();
        // Start is always delivered.
        assert!(throttle.should_emit(0, Some(200_000), t0));
        // Small delta within 50ms is suppressed.
        assert!(!throttle.should_emit(1024, Some(200_000), t0 + Duration::from_millis(10)));
        // Crossing 64 KiB emits.
        assert!(throttle.should_emit(
            DOWNLOAD_PROGRESS_MIN_BYTES,
            Some(200_000),
            t0 + Duration::from_millis(20)
        ));
        // Crossing 50ms emits even with small byte delta.
        assert!(throttle.should_emit(
            DOWNLOAD_PROGRESS_MIN_BYTES + 128,
            Some(200_000),
            t0 + Duration::from_millis(20) + DOWNLOAD_PROGRESS_MIN_INTERVAL
        ));
        // Completion always emits immediately.
        assert!(throttle.should_emit(
            200_000,
            Some(200_000),
            t0 + Duration::from_millis(25) + DOWNLOAD_PROGRESS_MIN_INTERVAL
        ));
    }
}
