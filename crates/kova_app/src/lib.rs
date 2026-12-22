//! `kova_app` — startup binary, GPUI initialization and event loop for Kova IDE.
//!
//! This crate is the application entry point and one of the only two crates
//! allowed to depend on GPU windowing (`kova_ui` and `kova_app`).
//!
//! Phase 0 integration (`KOVA-016`): CLI file opening ([`cli`]), non-blocking load and
//! atomic `Cmd+S` / `Ctrl+S` saves on a 2-worker `tokio` runtime ([`io`]), and live theme
//! reload from `settings.toml` through `kova_config::ConfigWatcher` ([`theme_watch`]).
//! All background work starts only after the first frame, keeping cold start `< 120 ms`.

pub mod agent_handoff;
pub mod cli;
pub mod completion;
pub mod db_console;
pub mod db_runtime;
pub mod debug_sessions;
pub mod definition;
pub mod diagnostics;
pub mod herdr;
pub mod hover_doc;
pub mod install;
pub mod io;
pub mod ipc;
pub mod mcp;
pub mod menus;
pub mod parameter_info;
pub mod project_lifecycle;
pub mod quick_fix;
pub mod test_runs;
pub mod theme_watch;
pub mod typescript_lsp;
pub mod updater;
pub mod worktree;
pub mod worktree_ui;

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext as _, Application, AsyncApp, Bounds, TitlebarOptions,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowId, WindowOptions, point, px,
    size,
};
use kova_config::KovaPaths;
use kova_ui::settings::{SettingsWriteRequest, SettingsWriteSink};
use kova_ui::{
    AgentHandoffCommand, AgentHandoffResult, AgentHandoffSink, BatchReviewHostCommand,
    BatchReviewHostSink, BlockedQueueSnapshot, FinishOperationResult, KovaTheme,
    MiniHerdrHostCommand, MiniHerdrHostSink, ProjectHostCommand, ProjectHostSink, SaveRequest,
    SaveSink, StartupMetrics, StatusKind, UpdateHostCommand, UpdateHostSink, WorkspaceShell,
    WorktreeBarSnapshot, WorktreeHostCommand, WorktreeHostSink, canonicalize_or_raw,
};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::{mpsc, oneshot};

use crate::cli::FileTarget;
use crate::io::{FileLoadError, LoadedFile};
use crate::theme_watch::ThemeWatchEvent;

/// Name of this crate as declared in its `Cargo.toml`.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

/// Number of `tokio` worker threads (file I/O + config watcher) kept small for the RAM budget.
pub const IO_WORKER_THREADS: usize = 2;

const DEFAULT_WINDOW_WIDTH_PX: f32 = 1280.0;
const DEFAULT_WINDOW_HEIGHT_PX: f32 = 800.0;
const MIN_WINDOW_WIDTH_PX: f32 = 640.0;
const MIN_WINDOW_HEIGHT_PX: f32 = 400.0;

/// Launch configuration options controlling startup probing and budget enforcement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AppLaunchOptions {
    /// Exit cleanly right after the first painted frame has been recorded.
    pub exit_after_first_frame: bool,
    /// Return a failing [`ExitCode`] if cold-start or RSS budgets are exceeded.
    pub assert_budgets: bool,
}

impl AppLaunchOptions {
    /// Parses [`AppLaunchOptions`] from process environment variables and CLI arguments.
    ///
    /// Supported triggers:
    /// - `KOVA_STARTUP_PROBE=1` or `--probe-startup`: sets `exit_after_first_frame = true`
    /// - `KOVA_ASSERT_BUDGETS=1` or `--assert-startup-budget`: sets `assert_budgets = true`
    #[must_use]
    pub fn from_env_and_args() -> Self {
        let probe_env = env_flag_enabled("KOVA_STARTUP_PROBE");
        let assert_env = env_flag_enabled("KOVA_ASSERT_BUDGETS");

        let mut probe_arg = false;
        let mut assert_arg = false;
        for arg in std::env::args().skip(1) {
            if arg == "--probe-startup" {
                probe_arg = true;
            } else if arg == "--assert-startup-budget" {
                assert_arg = true;
            }
        }

        Self {
            exit_after_first_frame: probe_env || probe_arg,
            assert_budgets: assert_env || assert_arg,
        }
    }
}

fn env_flag_enabled(key: &str) -> bool {
    std::env::var(key).is_ok_and(|value| {
        let trimmed = value.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

/// Starts the Kova IDE desktop application using process environment and CLI options.
pub fn run() -> ExitCode {
    run_with_options(Instant::now(), AppLaunchOptions::from_env_and_args())
}

/// What the window should open with, as parsed from the command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchRequest {
    /// File to open (`None` keeps the built-in welcome document).
    pub target: Option<FileTarget>,
    /// Project directory shown in the *Project* dock (`kova <project-dir>`, `KOVA-025`).
    pub project_root: Option<PathBuf>,
    /// Configuration directory override (`--config-dir`).
    pub config_dir_override: Option<PathBuf>,
}

impl LaunchRequest {
    /// Builds the request from the parsed positional argument: an existing directory becomes
    /// the project root (`kova <project-dir>`), anything else the file to open.
    #[must_use]
    pub fn from_cli(target: Option<FileTarget>, config_dir_override: Option<PathBuf>) -> Self {
        match target {
            Some(dir) if dir.path.is_dir() => Self {
                target: None,
                project_root: Some(dir.path),
                config_dir_override,
            },
            target => Self {
                target,
                project_root: None,
                config_dir_override,
            },
        }
    }
}

/// Results delivered from `tokio` tasks to one [`WorkspaceShell`] window on the GPUI thread.
#[derive(Debug)]
pub enum AppEvent {
    /// The CLI or `File → Open File…` target finished loading (or failed to load).
    FileLoaded {
        /// The requested file and cursor position.
        target: FileTarget,
        /// Load outcome.
        result: Result<LoadedFile, FileLoadError>,
    },
    /// A background save finished.
    SaveFinished {
        /// Ticket of the save request.
        ticket: kova_ui::SaveTicket,
        /// `Err` carries a human-readable I/O error.
        result: Result<(), String>,
        /// Formatted document text produced by Format on Save (`KOVA-129`), when changed.
        formatted_text: Option<String>,
    },
    /// Theme or configuration update from the config watcher.
    Theme(ThemeWatchEvent),
    /// A background `settings.toml` write from the Settings view finished (`KOVA-029`).
    SettingsWritten(Result<(), String>),
    /// The configuration watcher could not be started.
    ConfigUnavailable(String),
    /// A selected language-server process could not be started.
    LanguageServerUnavailable(String),
    /// A batch of `JUnit` / `Cargo` *Test Runner* events for run `run_id` (`KOVA-040`, `KOVA-104`).
    TestEvents {
        /// Worktree owning this test run.
        worktree_id: Option<kova_core::WorktreeId>,
        /// Run identifier from the shell's request.
        run_id: u64,
        /// Events in arrival order.
        events: Vec<kova_tools::junit::TestEvent>,
    },
    /// A batch of streamed `Build Project` events for run `run_id` (`KOVA-058`, `KOVA-104`).
    BuildEvents {
        /// Worktree owning this build.
        worktree_id: Option<kova_core::WorktreeId>,
        /// Run identifier from the shell's build request.
        run_id: u64,
        /// Events in arrival order.
        events: Vec<kova_ui::BuildEvent>,
    },
    /// A batch of default project run (`▶`) events for run `run_id` (`KOVA-083`, `KOVA-104`).
    ProjectRunEvents {
        /// Worktree owning this run.
        worktree_id: Option<kova_core::WorktreeId>,
        /// Run identifier from the shell's project run request.
        run_id: u64,
        /// Events in arrival order.
        events: Vec<kova_tools::junit::RunEvent>,
    },
    /// Listening-service port badge update for a worktree project run (`KOVA-105`).
    WorktreePortBadge {
        /// Worktree owning this run.
        worktree_id: Option<kova_core::WorktreeId>,
        /// Run identifier from the shell's project run request.
        run_id: u64,
        /// Updated badge snapshot (`None` clears the badge).
        badge: Option<kova_core::WorktreePortBadge>,
    },
    /// Clears previous compiler/build diagnostics at the start of a build or test run (`KOVA-058`, `KOVA-104`).
    ClearBuildProblems {
        /// Worktree whose build problems are cleared.
        worktree_id: Option<kova_core::WorktreeId>,
    },
    /// Compile diagnostics of one file reported by the build server or compiler (`KOVA-040`, `KOVA-058`, `KOVA-104`).
    BuildProblems {
        /// Worktree owning these build problems.
        worktree_id: Option<kova_core::WorktreeId>,
        /// Project-relative file.
        file: String,
        /// Problems (empty clears the file).
        problems: Vec<kova_ui::ProblemEntry>,
    },
    /// The `Recent Projects` list changed or finished loading (`KOVA-049`).
    RecentProjects(Result<Vec<kova_core::RecentProject>, String>),
    /// An update of debug session `session_id` (`KOVA-041`, `KOVA-104`).
    Debug {
        /// Worktree owning this debug session.
        worktree_id: Option<kova_core::WorktreeId>,
        /// Session identifier from the shell's start request.
        session_id: u64,
        /// Update for the *Debugger* dock.
        update: kova_ui::DebugUpdate,
    },
    /// *Go to Definition* resolution completed (`KOVA-051`).
    DefinitionResolved {
        /// Request identifier for stale-reply filtering.
        request_id: u64,
        /// Resolution outcome.
        outcome: kova_ui::DefinitionOutcome,
    },
    /// Code-completion proposals arrived from Level 1 or Level 2 (`jdt.ls`) (`KOVA-052`).
    CompletionResolved {
        /// Request identifier for stale-reply filtering.
        request_id: u64,
        /// Resolution outcome.
        outcome: kova_ui::CompletionOutcome,
    },
    /// Quick Documentation payload arrived from Level 1/1.5 or Level 2 (`jdt.ls`) (`KOVA-075`).
    HoverDocResolved {
        /// Request identifier for stale-reply filtering.
        request_id: u64,
        /// Resolution outcome.
        outcome: Box<kova_ui::HoverDocOutcome>,
    },
    /// Instant local unresolved-symbol analysis finished for one document (`KOVA-076`).
    LocalDiagnostics {
        /// Request identifier for stale-reply filtering.
        request_id: u64,
        /// Document key that was analyzed.
        path: PathBuf,
        /// Buffer revision the diagnostics were computed for.
        revision: u64,
        /// Local semantic diagnostics.
        diagnostics: Vec<kova_core::diagnostics::EditorDiagnostic>,
    },
    /// Language-server diagnostics of one document changed (`KOVA-076`).
    LspDiagnostics {
        /// Absolute document path.
        path: PathBuf,
        /// Document version reported by the server.
        version: Option<i32>,
        /// Diagnostics in UTF-16 coordinates.
        diagnostics: Vec<kova_ui::diagnostics::LspDiagnosticInput>,
    },
    /// Persisted workspace session and open tab buffers finished loading (`KOVA-078`).
    SessionRestored {
        /// Canonical project root for stale-reply verification.
        root: PathBuf,
        /// Sanitized workspace session.
        session: kova_core::WorkspaceSession,
        /// Tab buffers loaded concurrently on the `tokio` runtime.
        loaded_tabs: Vec<kova_ui::RestoredSessionTab>,
        /// Whether `session.expanded_dirs` came from an existing `session.json` file.
        apply_expanded_dirs: bool,
        /// Optional warning when `session.json` was corrupted and fell back to defaults.
        warning: Option<String>,
    },
    /// Parameter Info overload signatures arrived from Level 1/1.5 or Level 2 (`jdt.ls`) (`KOVA-077`).
    ParameterInfoResolved {
        /// Request identifier for stale-reply filtering.
        request_id: u64,
        /// Resolution outcome.
        outcome: kova_ui::ParameterInfoOutcome,
    },
    /// Quick Fix items arrived from Level 1 or Level 2 (`jdt.ls` code actions) (`KOVA-081`).
    QuickFixResolved {
        /// Request identifier for stale-reply filtering.
        request_id: u64,
        /// Resolution outcome.
        outcome: kova_ui::QuickFixOutcome,
    },
    /// A lazy LSP code action finished executing (`KOVA-081`).
    QuickFixExecuted {
        /// Edits and optional status message.
        outcome: kova_ui::QuickFixExecuteOutcome,
    },
    /// Updated per-project worktree top-bar snapshot (`KOVA-097`).
    WorktreeBarUpdated(WorktreeBarSnapshot),
    /// Updated global cross-project `Blocked` agent queue snapshot (`KOVA-097`).
    BlockedQueueUpdated(BlockedQueueSnapshot),
    /// Completed `Finish` menu operation (`KOVA-097`).
    FinishOperationCompleted(FinishOperationResult),
    /// Completed Crash/Debug-to-Agent handoff delivery (`KOVA-106`).
    AgentHandoffCompleted(AgentHandoffResult),
    /// Local IPC request arrived from the `kova` CLI or `kova mcp` (`KOVA-142`, `KOVA-143`).
    IpcRequest {
        /// Decoded IPC command.
        request: ipc::IpcRequest,
        /// Oneshot channel for delivering the response back to the socket handler.
        reply: oneshot::Sender<ipc::IpcResponse>,
    },
    /// Asynchronous database engine event delivered from `db_runtime` (`KOVA-067`..`KOVA-069`).
    Database(kova_ui::DatabaseEvent),
}

/// Process-wide events independent of any single window's lifetime (`KOVA-054`).
#[derive(Debug)]
pub enum ProcessEvent {
    /// Theme or `settings.toml` update from the global config watcher.
    Theme(ThemeWatchEvent),
    /// The configuration watcher could not be started.
    ConfigUnavailable(String),
    /// The persisted `Recent Projects` list finished loading or updating.
    RecentProjects(Result<Vec<kova_core::RecentProject>, String>),
    /// Startup resolution of the last opened project finished after the first frame (`KOVA-078`).
    StartupProjectResolved {
        /// Cleaned list of existing recent projects.
        recent: Vec<kova_core::RecentProject>,
        /// Existing recent project root to auto-open in the initial window, if any.
        target_root: Option<PathBuf>,
        /// Non-blocking warning if the previous recent project directory vanished.
        missing_notice: Option<String>,
    },
    /// A window requested a multi-window or `Recent Projects` host operation.
    ProjectHost(ProjectHostCommand),
    /// A window switched its bound project root (`KOVA-079`).
    WindowProjectChanged {
        /// Identifier of the window whose project root changed.
        window_id: WindowId,
        /// Newly bound project root.
        root: PathBuf,
    },
    /// A window or global menu requested a self-update host command (`KOVA-072`).
    UpdateHost(UpdateHostCommand),
    /// Background self-update worker progress or completion event (`KOVA-072`).
    UpdateWorker(updater::UpdateWorkerEvent),
    /// A window emitted a worktree top-bar, blocked queue, or finish command (`KOVA-097`).
    WorktreeHost {
        /// Identifier of the originating window, if known.
        source_window: Option<WindowId>,
        /// Command to execute.
        command: WorktreeHostCommand,
    },
    /// Mini-Herdr right-panel command (`KOVA-103`).
    MiniHerdrHost {
        /// Identifier of the originating window, if known.
        source_window: Option<WindowId>,
        /// Command emitted by Mini-Herdr (`LaunchSession`, `SendPrompt`, `RespondBlocked`, `OpenFileLink`).
        command: MiniHerdrHostCommand,
    },
    /// Confirmed Crash/Debug-to-Agent handoff command (`KOVA-106`).
    AgentHandoff {
        /// Identifier of the originating window, if known.
        source_window: Option<WindowId>,
        /// Confirmed redacted handoff payload targeting the active worktree agent.
        command: AgentHandoffCommand,
    },
    /// Batch Review agent handoff command (`KOVA-100`).
    BatchReviewHost {
        /// Identifier of the originating window, if known.
        source_window: Option<WindowId>,
        /// Command emitted by Batch Review (`HandoffToAgent`).
        command: BatchReviewHostCommand,
    },
    /// Background Git worktree status refresh completed off the UI thread (`KOVA-123`).
    WorktreeBarRefreshed {
        /// Owning project identity.
        project_id: kova_core::ProjectId,
        /// Owning project root used to locate the target window.
        project_root: PathBuf,
        /// Fresh Git worktree entries collected on a blocking worker thread.
        entries: Vec<kova_tools::git::WorktreeEntry>,
    },
    /// Background single or bulk worktree removal/prune completed off the UI thread.
    WorktreeCleanupFinished {
        /// Originating window, if any.
        source_window: Option<WindowId>,
        /// Owning project root.
        project_root: PathBuf,
        /// Optional owning project identity for refreshing the bar snapshot.
        project_id: Option<kova_core::ProjectId>,
        /// User-facing status notice.
        message: String,
        /// Whether cleanup failed.
        is_error: bool,
    },
}

/// One registered workspace window and its dedicated event channel (`KOVA-054`).
#[derive(Debug, Clone)]
pub struct WindowSlot<Id, W, S> {
    /// Window identifier.
    pub id: Id,
    /// Window handle.
    pub window: W,
    /// Per-window event sender.
    pub events_tx: S,
    /// Cached project root bound to this window (`KOVA-079`).
    pub project_root: Option<PathBuf>,
}

/// Registry of live workspace windows used for active-window routing and broadcasts (`KOVA-054`).
#[derive(Debug)]
pub struct WindowRegistry<Id, W, S> {
    slots: Vec<WindowSlot<Id, W, S>>,
}

impl<Id: Copy + Eq, W, S> Default for WindowRegistry<Id, W, S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Id: Copy + Eq, W, S> WindowRegistry<Id, W, S> {
    /// Creates an empty registry.
    #[must_use]
    pub const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    /// Registers `(id, window, events_tx)` with no cached project root, replacing any previous
    /// entry with the same `id`.
    pub fn register(&mut self, id: Id, window: W, events_tx: S) {
        self.register_with_root(id, window, events_tx, None);
    }

    /// Registers `(id, window, events_tx, project_root)`, replacing any previous entry with the
    /// same `id`.
    pub fn register_with_root(
        &mut self,
        id: Id,
        window: W,
        events_tx: S,
        project_root: Option<PathBuf>,
    ) {
        self.slots.retain(|slot| slot.id != id);
        self.slots.push(WindowSlot {
            id,
            window,
            events_tx,
            project_root,
        });
    }

    /// Updates the cached project root of window `id` if it is registered.
    pub fn set_project_root(&mut self, id: Id, project_root: Option<PathBuf>) -> bool {
        let Some(slot) = self.slots.iter_mut().find(|slot| slot.id == id) else {
            return false;
        };
        slot.project_root = project_root;
        true
    }

    /// Removes the window with `id` if present.
    pub fn remove(&mut self, id: Id) -> Option<WindowSlot<Id, W, S>> {
        let index = self.slots.iter().position(|slot| slot.id == id)?;
        Some(self.slots.remove(index))
    }

    /// Prunes every slot for which `is_alive(&slot.id)` returns `false`, returning the number
    /// of removed windows.
    pub fn prune_with(&mut self, mut is_alive: impl FnMut(&Id) -> bool) -> usize {
        let before = self.slots.len();
        self.slots.retain(|slot| is_alive(&slot.id));
        before - self.slots.len()
    }

    /// Looks up the slot for `id`.
    #[must_use]
    pub fn slot_for(&self, id: Id) -> Option<&WindowSlot<Id, W, S>> {
        self.slots.iter().find(|slot| slot.id == id)
    }

    /// Resolves the active window if registered, falling back to the most recently registered
    /// open window.
    #[must_use]
    pub fn resolve_target(&self, active_id: Option<Id>) -> Option<&WindowSlot<Id, W, S>> {
        if let Some(id) = active_id
            && let Some(slot) = self.slot_for(id)
        {
            return Some(slot);
        }
        self.slots.last()
    }

    /// All currently registered slots in registration order.
    #[must_use]
    pub fn slots(&self) -> &[WindowSlot<Id, W, S>] {
        &self.slots
    }

    /// Number of registered windows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether no windows are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

/// Finds the first window identifier whose project root matches `target_root` canonically.
pub fn find_matching_window_id<Id: Copy>(
    target_root: &Path,
    entries: impl IntoIterator<Item = (Id, Option<PathBuf>)>,
) -> Option<Id> {
    let target = canonicalize_or_raw(target_root);
    entries
        .into_iter()
        .find(|(_, root)| {
            root.as_deref()
                .is_some_and(|r| canonicalize_or_raw(r) == target)
        })
        .map(|(id, _)| id)
}

/// Outcome of resolving which project (if any) to open automatically on cold start (`KOVA-078`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupProjectResolution {
    /// Cleaned list of existing recent projects, most recent first.
    pub recent: Vec<kova_core::RecentProject>,
    /// Most recent existing project root to auto-open, if any.
    pub target_root: Option<PathBuf>,
    /// Non-blocking warning when the latest recent project directory no longer exists.
    pub missing_notice: Option<String>,
}

/// Resolves the startup project from [`kova_core::RecentProjectsStore`] and removes any
/// entries whose directory no longer exists on disk (`KOVA-078`).
#[must_use]
pub fn resolve_startup_project(paths: &KovaPaths) -> StartupProjectResolution {
    let mut store = kova_core::RecentProjectsStore::load(paths.clone());
    let entries = store.entries();
    let missing_head: Vec<kova_core::RecentProject> = entries
        .iter()
        .take_while(|entry| !entry.root.is_dir())
        .cloned()
        .collect();
    for entry in &entries {
        if !entry.root.is_dir() {
            drop(store.remove(&entry.root));
        }
    }
    let recent = store.menu_entries(usize::MAX);
    let target_root = recent.first().map(|project| project.root.clone());
    let missing_notice = match missing_head.as_slice() {
        [] => None,
        [only] => Some(match &target_root {
            Some(fallback) => format!(
                "Last project '{}' no longer exists and was removed; opened '{}'",
                only.root.display(),
                fallback.display()
            ),
            None => format!(
                "Last project '{}' no longer exists and was removed from Recent Projects",
                only.root.display()
            ),
        }),
        many => Some(match &target_root {
            Some(fallback) => format!(
                "Last {} recent projects no longer exist and were removed; opened '{}'",
                many.len(),
                fallback.display()
            ),
            None => format!(
                "Last {} recent projects no longer exist and were removed from Recent Projects",
                many.len()
            ),
        }),
    };
    StartupProjectResolution {
        recent,
        target_root,
        missing_notice,
    }
}

/// Outcome of loading a [`kova_core::WorkspaceSession`] and its open tab buffers off-thread (`KOVA-078`).
#[derive(Debug)]
pub struct LoadedSessionPayload {
    /// Canonical project root from [`kova_core::ProjectMetadata::inspect`].
    pub root: PathBuf,
    /// Restored and sanitized workspace session.
    pub session: kova_core::WorkspaceSession,
    /// Tab buffers loaded concurrently in original tab order.
    pub loaded_tabs: Vec<kova_ui::RestoredSessionTab>,
    /// Whether `session.expanded_dirs` came from an existing `session.json` file.
    pub apply_expanded_dirs: bool,
    /// Optional diagnostic warning if `session.json` was corrupted and fell back to defaults.
    pub warning: Option<String>,
}

/// Loads and sanitizes the persisted session for `root` and reads all open tab files in parallel.
///
/// # Errors
///
/// Returns a human-readable error if `root` cannot be inspected as a valid project directory.
pub async fn load_session_for_project(
    paths: KovaPaths,
    root: PathBuf,
) -> Result<LoadedSessionPayload, String> {
    let (metadata, session, apply_expanded_dirs, warning) =
        tokio::task::spawn_blocking(move || {
            let metadata = kova_core::ProjectMetadata::inspect(&root, &paths)
                .map_err(|err| err.to_string())?;
            let has_saved_session = metadata.cache_dir.join("session.json").is_file();
            let (mut session, warning) =
                kova_core::load_workspace_session_or_default(&paths, &metadata);
            session.sanitize_against_project(&metadata.root);
            let apply_expanded_dirs = has_saved_session && warning.is_none();
            Ok::<_, String>((metadata, session, apply_expanded_dirs, warning))
        })
        .await
        .map_err(|err| err.to_string())??;

    let mut set = tokio::task::JoinSet::new();
    for (idx, tab) in session.open_tabs.iter().cloned().enumerate() {
        let abs_path = metadata.root.join(&tab.rel_path);
        set.spawn(async move {
            let restored = match io::load_file_for_editor(&abs_path).await {
                Ok(LoadedFile::Existing { buffer, .. }) => kova_ui::RestoredSessionTab {
                    tab,
                    buffer: Some(buffer),
                    error: None,
                },
                Ok(LoadedFile::NewFile { .. }) => kova_ui::RestoredSessionTab {
                    tab,
                    buffer: None,
                    error: None,
                },
                Err(err) => kova_ui::RestoredSessionTab {
                    tab,
                    buffer: None,
                    error: Some(err.to_string()),
                },
            };
            (idx, restored)
        });
    }

    let mut ordered: Vec<Option<kova_ui::RestoredSessionTab>> = vec![None; session.open_tabs.len()];
    while let Some(joined) = set.join_next().await {
        if let Ok((idx, restored)) = joined
            && let Some(slot) = ordered.get_mut(idx)
        {
            *slot = Some(restored);
        }
    }
    let loaded_tabs = ordered.into_iter().flatten().collect();

    Ok(LoadedSessionPayload {
        root: metadata.root,
        session,
        loaded_tabs,
        apply_expanded_dirs,
        warning,
    })
}

/// Sanitizes and atomically persists `session` under `paths`.
///
/// # Errors
///
/// Returns a human-readable error if project inspection or atomic file replacement fails.
pub fn persist_workspace_session(
    paths: &KovaPaths,
    mut session: kova_core::WorkspaceSession,
) -> Result<PathBuf, String> {
    let metadata = kova_core::ProjectMetadata::inspect(&session.project_root, paths)
        .map_err(|err| err.to_string())?;
    session.project_root.clone_from(&metadata.root);
    session.workspace_hash = metadata.workspace_hash;
    session.sanitize_against_project(&metadata.root);
    kova_core::save_workspace_session(paths, &session).map_err(|err| err.to_string())
}

enum SessionWriteCommand {
    Save(kova_core::WorkspaceSession),
    Flush(oneshot::Sender<()>),
}

/// Serialized background writer coalescing session saves per project root (`KOVA-078`).
#[derive(Debug, Clone)]
pub(crate) struct SessionWriteHandle {
    tx: mpsc::UnboundedSender<SessionWriteCommand>,
}

impl SessionWriteHandle {
    pub(crate) fn start(runtime: &Handle, config_dir_override: Option<PathBuf>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<SessionWriteCommand>();
        runtime.spawn(async move {
            while let Some(first) = rx.recv().await {
                let mut latest_by_root: HashMap<PathBuf, kova_core::WorkspaceSession> =
                    HashMap::new();
                let mut flushes: Vec<oneshot::Sender<()>> = Vec::new();
                match first {
                    SessionWriteCommand::Save(session) => {
                        latest_by_root.insert(session.project_root.clone(), session);
                    }
                    SessionWriteCommand::Flush(ack) => flushes.push(ack),
                }
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        SessionWriteCommand::Save(session) => {
                            latest_by_root.insert(session.project_root.clone(), session);
                        }
                        SessionWriteCommand::Flush(ack) => flushes.push(ack),
                    }
                }
                for (_, session) in latest_by_root {
                    let config_dir = config_dir_override.clone();
                    drop(
                        tokio::task::spawn_blocking(move || {
                            if let Ok(paths) = theme_watch::resolve_paths(config_dir.as_deref()) {
                                drop(persist_workspace_session(&paths, session));
                            }
                        })
                        .await,
                    );
                }
                for ack in flushes {
                    let _ = ack.send(());
                }
            }
        });
        Self { tx }
    }

    pub(crate) fn enqueue(&self, session: kova_core::WorkspaceSession) {
        drop(self.tx.send(SessionWriteCommand::Save(session)));
    }

    pub(crate) fn flush_async(&self, runtime: &Handle) -> oneshot::Receiver<()> {
        let (done_tx, done_rx) = oneshot::channel();
        let (flush_tx, flush_rx) = oneshot::channel();
        if self.tx.send(SessionWriteCommand::Flush(flush_tx)).is_err() {
            let _ = done_tx.send(());
            return done_rx;
        }
        runtime.spawn(async move {
            drop(tokio::time::timeout(Duration::from_secs(2), flush_rx).await);
            let _ = done_tx.send(());
        });
        done_rx
    }

    pub(crate) fn flush_blocking(&self, runtime: &Handle) {
        let (flush_tx, flush_rx) = oneshot::channel();
        if self.tx.send(SessionWriteCommand::Flush(flush_tx)).is_ok() {
            drop(runtime.block_on(async move {
                tokio::time::timeout(Duration::from_secs(2), flush_rx).await
            }));
        }
    }
}

/// Process-wide GPUI global holding shared runtime, process channel, and open windows.
pub(crate) struct AppHostState {
    pub(crate) runtime: Handle,
    pub(crate) process_tx: mpsc::UnboundedSender<ProcessEvent>,
    pub(crate) registry:
        WindowRegistry<WindowId, WindowHandle<WorkspaceShell>, mpsc::UnboundedSender<AppEvent>>,
    /// Latest `Recent Projects` list, seeded into windows opened later (`KOVA-065`).
    pub(crate) recent_projects: Vec<kova_core::RecentProject>,
    /// Whether `--probe-startup` / `KOVA_STARTUP_PROBE=1` was passed (`KOVA-072`).
    pub(crate) exit_after_first_frame: bool,
    /// Optional `--config-dir` override from CLI (`KOVA-078`).
    pub(crate) config_dir_override: Option<PathBuf>,
    /// Serialized background writer for workspace sessions (`KOVA-078`).
    pub(crate) session_writer: SessionWriteHandle,
    /// Process-wide self-update controller (`KOVA-072`).
    pub(crate) update_controller: updater::UpdateController,
    /// Headless coordinator for worktree top bar, blocked queue, and finish actions (`KOVA-097`).
    pub(crate) worktree_coordinator: worktree_ui::WorktreeUiCoordinator,
    /// Process-wide isolated database engine (`0 B` driver RAM until first DB action).
    pub(crate) db_engine: Arc<kova_tools::db::DatabaseEngine>,
}

impl gpui::Global for AppHostState {}

pub(crate) fn prune_closed_windows(cx: &mut App) {
    let live: HashSet<WindowId> = cx.windows().into_iter().map(|w| w.window_id()).collect();
    cx.global_mut::<AppHostState>()
        .registry
        .prune_with(|id| live.contains(id));
}

pub(crate) fn resolve_target_window(
    cx: &mut App,
) -> Option<(
    WindowHandle<WorkspaceShell>,
    mpsc::UnboundedSender<AppEvent>,
)> {
    prune_closed_windows(cx);
    let active_id = cx.active_window().map(|w| w.window_id());
    cx.global::<AppHostState>()
        .registry
        .resolve_target(active_id)
        .map(|slot| (slot.window, slot.events_tx.clone()))
}

/// Builds the `tokio` runtime used for editor I/O ([`IO_WORKER_THREADS`] workers).
///
/// # Errors
///
/// Returns the OS error when worker threads cannot be spawned.
pub fn build_io_runtime() -> std::io::Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(IO_WORKER_THREADS)
        .max_blocking_threads(IO_WORKER_THREADS * 2)
        .thread_name("kova-io")
        .enable_all()
        .build()
}

/// Creates the [`SaveSink`] that writes snapshots atomically on `runtime` (running Format on Save
/// via Biome/Prettier when enabled, `KOVA-129`) and reports [`AppEvent::SaveFinished`] through
/// `events`.
#[must_use]
pub fn save_sink(runtime: Handle, events: mpsc::UnboundedSender<AppEvent>) -> SaveSink {
    Arc::new(move |request: SaveRequest| {
        let events = events.clone();
        runtime.spawn(async move {
            let SaveRequest {
                path,
                snapshot,
                ticket,
                project_root,
                format_on_save,
            } = request;
            let (snapshot_to_write, formatted_text) =
                if format_on_save && kova_tools::js_tools::is_js_tool_supported_path(&path) {
                    let original = snapshot.text();
                    match kova_tools::js_tools::format_js_document(
                        project_root.as_deref(),
                        &path,
                        &original,
                    )
                    .await
                    {
                        Some(outcome) if outcome.formatted_text != original => (
                            kova_buffer::Buffer::from_text(&outcome.formatted_text).snapshot(),
                            Some(outcome.formatted_text),
                        ),
                        _ => (snapshot, None),
                    }
                } else {
                    (snapshot, None)
                };
            let result = io::atomic_write_snapshot(&path, snapshot_to_write)
                .await
                .map_err(|err| err.to_string());
            let formatted_text = if result.is_ok() { formatted_text } else { None };
            drop(events.send(AppEvent::SaveFinished {
                ticket,
                result,
                formatted_text,
            }));
        });
    })
}

/// Creates the [`SettingsWriteSink`] used by the Settings view (`KOVA-029`).
///
/// Writes are serialized on one `tokio` task that always persists the latest request
/// (older queued edits are superseded), so `settings.toml` can never end up with an older
/// document than the GUI shows. Each write is atomic (`SettingsDocument::save_to_file`) and
/// runs on a blocking thread; the result comes back as [`AppEvent::SettingsWritten`].
#[must_use]
pub fn settings_write_sink(
    runtime: &Handle,
    events: mpsc::UnboundedSender<AppEvent>,
) -> SettingsWriteSink {
    let (tx, mut rx) = mpsc::unbounded_channel::<SettingsWriteRequest>();
    runtime.spawn(async move {
        while let Some(mut request) = rx.recv().await {
            while let Ok(newer) = rx.try_recv() {
                request = newer;
            }
            let result = tokio::task::spawn_blocking(move || {
                request
                    .document
                    .save_to_file(&request.path)
                    .map_err(|err| err.to_string())
            })
            .await
            .unwrap_or_else(|err| Err(err.to_string()));
            if events.send(AppEvent::SettingsWritten(result)).is_err() {
                break;
            }
        }
    });
    Arc::new(move |request: SettingsWriteRequest| {
        drop(tx.send(request));
    })
}

/// Returns `true` when cold start without explicit CLI arguments should resolve and
/// auto-open the most recent project (`KOVA-078`).
#[must_use]
pub const fn should_auto_open_startup_project(
    request: &LaunchRequest,
    exit_after_first_frame: bool,
) -> bool {
    !exit_after_first_frame && request.project_root.is_none() && request.target.is_none()
}

/// Starts the post-first-frame process-level background work (loading `Recent Projects`,
/// resolving startup auto-open, and watching `settings.toml`) plus any initial CLI file target.
/// Never blocks the caller.
pub fn spawn_background_work(
    runtime: &Handle,
    request: LaunchRequest,
    exit_after_first_frame: bool,
    process_events: &mpsc::UnboundedSender<ProcessEvent>,
    initial_window_events: &mpsc::UnboundedSender<AppEvent>,
) {
    if should_auto_open_startup_project(&request, exit_after_first_frame) {
        let process_events = process_events.clone();
        let config_dir = request.config_dir_override.clone();
        runtime.spawn(async move {
            let outcome = tokio::task::spawn_blocking(move || {
                let paths = theme_watch::resolve_paths(config_dir.as_deref())
                    .map_err(|err| err.to_string())?;
                Ok::<_, String>(resolve_startup_project(&paths))
            })
            .await
            .unwrap_or_else(|err| Err(err.to_string()));
            match outcome {
                Ok(resolved) => {
                    drop(process_events.send(ProcessEvent::StartupProjectResolved {
                        recent: resolved.recent,
                        target_root: resolved.target_root,
                        missing_notice: resolved.missing_notice,
                    }));
                }
                Err(message) => {
                    drop(process_events.send(ProcessEvent::RecentProjects(Err(message))));
                }
            }
        });
    } else {
        let recent = request.project_root.clone().map_or(
            menus::RecentProjectsUpdate::Load,
            menus::RecentProjectsUpdate::Record,
        );
        menus::spawn_recent_update_with_config(
            runtime,
            process_events,
            recent,
            request.config_dir_override.clone(),
        );
    }

    if let Some(target) = request.target {
        let events = initial_window_events.clone();
        runtime.spawn(async move {
            let result = io::load_file_for_editor(&target.path).await;
            drop(events.send(AppEvent::FileLoaded { target, result }));
        });
    }

    let process_events = process_events.clone();
    let config_dir = request.config_dir_override;
    runtime.spawn(async move {
        let paths = match theme_watch::resolve_paths(config_dir.as_deref()) {
            Ok(paths) => paths,
            Err(err) => {
                drop(process_events.send(ProcessEvent::ConfigUnavailable(err.to_string())));
                return;
            }
        };
        let (theme_tx, mut theme_rx) = mpsc::unbounded_channel();
        // The watcher's initial scan is synchronous disk I/O: keep it off the async workers.
        let started =
            tokio::task::spawn_blocking(move || theme_watch::start(paths, theme_tx)).await;
        let watch = match started {
            Ok(Ok(watch)) => watch,
            Ok(Err(err)) => {
                drop(process_events.send(ProcessEvent::ConfigUnavailable(err.to_string())));
                return;
            }
            Err(err) => {
                drop(process_events.send(ProcessEvent::ConfigUnavailable(err.to_string())));
                return;
            }
        };
        // Keeps `watch` alive for as long as the process event loop is running.
        while let Some(event) = theme_rx.recv().await {
            if process_events.send(ProcessEvent::Theme(event)).is_err() {
                break;
            }
        }
        drop(watch);
    });
}

/// Applies one [`AppEvent`] to `shell` on the GPUI thread.
#[allow(
    clippy::too_many_lines,
    reason = "central AppEvent dispatch table covering all background host events"
)]
pub fn handle_app_event(
    shell: &mut WorkspaceShell,
    event: AppEvent,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<'_, WorkspaceShell>,
) {
    match event {
        AppEvent::FileLoaded { target, result } => match result {
            Ok(LoadedFile::Existing { path, buffer }) => {
                shell.open_document(path, Some(buffer), target.line, target.column, window, cx);
            }
            Ok(LoadedFile::NewFile { path }) => {
                shell.open_document(path, None, target.line, target.column, window, cx);
            }
            Err(err) => shell.report_open_error(err.to_string(), cx),
        },
        AppEvent::SaveFinished {
            ticket,
            result,
            formatted_text,
        } => {
            shell.finish_save_formatted_with_window(ticket, result, formatted_text, window, cx);
        }
        AppEvent::Theme(ThemeWatchEvent::ThemeChanged(theme)) => {
            kova_ui::apply_live_theme(theme, cx);
            shell.clear_notice(cx);
        }
        AppEvent::Theme(ThemeWatchEvent::ConfigReloaded) => shell.clear_notice(cx),
        AppEvent::Theme(ThemeWatchEvent::Warning(message))
        | AppEvent::LanguageServerUnavailable(message) => {
            shell.set_notice(StatusKind::Warning, message, cx);
        }
        AppEvent::Theme(ThemeWatchEvent::Settings(source)) => {
            shell.update_settings_source(source, cx);
        }
        AppEvent::Theme(ThemeWatchEvent::SettingsInvalid(message)) => {
            shell.report_settings_error(message, cx);
        }
        AppEvent::SettingsWritten(result) => shell.finish_settings_write(result, cx),
        AppEvent::ConfigUnavailable(message) => shell.set_notice(
            StatusKind::Warning,
            format!("Live config reload unavailable: {message}"),
            cx,
        ),
        AppEvent::TestEvents {
            worktree_id,
            run_id,
            events,
        } => shell.apply_test_events(worktree_id.as_ref(), run_id, events, cx),
        AppEvent::BuildEvents {
            worktree_id,
            run_id,
            events,
        } => shell.apply_build_events(worktree_id.as_ref(), run_id, events, cx),
        AppEvent::ProjectRunEvents {
            worktree_id,
            run_id,
            events,
        } => {
            shell.apply_project_run_events(worktree_id.as_ref(), run_id, events, cx);
        }
        AppEvent::WorktreePortBadge {
            worktree_id,
            run_id,
            badge,
        } => {
            shell.apply_port_badge(worktree_id.as_ref(), run_id, badge, cx);
        }
        AppEvent::ClearBuildProblems { worktree_id } => {
            shell.clear_build_problems(worktree_id.as_ref(), cx);
        }
        AppEvent::BuildProblems {
            worktree_id,
            file,
            problems,
        } => {
            shell.set_build_problems(worktree_id.as_ref(), &file, problems, cx);
        }
        AppEvent::Debug {
            worktree_id,
            session_id,
            update,
        } => {
            shell.apply_debug_update(worktree_id.as_ref(), session_id, update, window, cx);
        }
        AppEvent::RecentProjects(Ok(recent)) => {
            menus::refresh_menus(&recent, cx);
            shell.set_recent_projects(recent, cx);
        }
        AppEvent::RecentProjects(Err(message)) => shell.set_notice(
            StatusKind::Warning,
            format!("Recent Projects unavailable: {message}"),
            cx,
        ),
        AppEvent::DefinitionResolved {
            request_id,
            outcome,
        } => shell.apply_definition_result(request_id, outcome, window, cx),
        AppEvent::CompletionResolved {
            request_id,
            outcome,
        } => shell.apply_completion_result(request_id, outcome, cx),
        AppEvent::HoverDocResolved {
            request_id,
            outcome,
        } => shell.apply_hover_doc_result(request_id, *outcome, cx),
        event @ (AppEvent::LocalDiagnostics { .. } | AppEvent::LspDiagnostics { .. }) => {
            diagnostics::apply_diagnostics_event(shell, event, cx);
        }
        AppEvent::SessionRestored {
            root,
            session,
            loaded_tabs,
            apply_expanded_dirs,
            warning,
        } => shell.apply_restored_session(
            &root,
            session,
            loaded_tabs,
            apply_expanded_dirs,
            warning,
            window,
            cx,
        ),
        AppEvent::ParameterInfoResolved {
            request_id,
            outcome,
        } => shell.apply_parameter_info_result(request_id, outcome, cx),
        AppEvent::QuickFixResolved {
            request_id,
            outcome,
        } => shell.apply_quick_fix_result(request_id, outcome, cx),
        AppEvent::QuickFixExecuted { outcome } => {
            shell.apply_quick_fix_executed(outcome, window, cx);
        }
        event @ (AppEvent::WorktreeBarUpdated(_)
        | AppEvent::BlockedQueueUpdated(_)
        | AppEvent::FinishOperationCompleted(_)
        | AppEvent::AgentHandoffCompleted(_)) => {
            apply_worktree_app_event(shell, event, cx);
        }
        AppEvent::IpcRequest { request, reply } => {
            let response = handle_ipc_request(shell, request, window, cx);
            drop(reply.send(response));
        }
        AppEvent::Database(event) => {
            shell.apply_database_event(event, window, cx);
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "central match table dispatching all local IPC commands onto WorkspaceShell"
)]
fn handle_ipc_request(
    shell: &mut WorkspaceShell,
    request: ipc::IpcRequest,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<'_, WorkspaceShell>,
) -> ipc::IpcResponse {
    let app_version = || {
        option_env!("KOVA_APP_VERSION")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .to_owned()
    };
    match request {
        ipc::IpcRequest::Ping => ipc::IpcResponse::Pong {
            version: app_version(),
            pid: std::process::id(),
        },
        ipc::IpcRequest::Open { path, line, column } => ipc::IpcResponse::Ok {
            message: shell.ipc_open_path(&path, line, column, window, cx),
        },
        ipc::IpcRequest::Diff { path } => ipc::IpcResponse::Ok {
            message: shell.ipc_open_diff(path.as_deref(), window, cx),
        },
        ipc::IpcRequest::Notify {
            message,
            project_root,
            worktree_id,
        } => {
            shell.ipc_notify_attention(
                &message,
                project_root.as_deref(),
                worktree_id.as_deref(),
                cx,
            );
            ipc::IpcResponse::Ok {
                message: "Notification delivered to Kova".to_owned(),
            }
        }
        ipc::IpcRequest::Status => {
            let state = shell.ipc_workspace_state(cx);
            ipc::IpcResponse::Status {
                snapshot: ipc::WorkspaceStatusSnapshot {
                    version: app_version(),
                    pid: std::process::id(),
                    active_project: state.active_project,
                    active_project_root: state.active_project_root,
                    active_worktree_branch: state.active_worktree_branch,
                    active_file: state.active_file,
                    open_tabs: state.open_tabs,
                    open_projects: state.open_projects,
                    modules: state.modules,
                    is_running: state.is_running,
                    blocked_count: state.blocked_count,
                },
            }
        }
        ipc::IpcRequest::Diagnostics { file } => {
            let items = shell
                .ipc_diagnostics(file.as_deref())
                .into_iter()
                .map(|d| ipc::IpcDiagnostic {
                    file: d.file,
                    line: d.line,
                    col: d.col,
                    severity: d.severity.to_owned(),
                    message: d.message,
                })
                .collect();
            ipc::IpcResponse::Diagnostics { items }
        }
        ipc::IpcRequest::RunLogs { tail, only_errors } => ipc::IpcResponse::RunLogs {
            lines: shell.ipc_run_logs(tail, only_errors),
        },
        ipc::IpcRequest::RunConfig { name } => match shell.ipc_run_config(name.as_deref(), cx) {
            Ok(message) => ipc::IpcResponse::Ok { message },
            Err(message) => ipc::IpcResponse::Error { message },
        },
        ipc::IpcRequest::Worktrees => {
            let items = shell
                .ipc_worktrees()
                .into_iter()
                .map(|w| ipc::IpcWorktree {
                    branch: w.branch,
                    is_main_base: w.is_main_base,
                    changed_count: w.changed_count,
                    is_active: w.is_active,
                })
                .collect();
            ipc::IpcResponse::Worktrees { items }
        }
        ipc::IpcRequest::SwitchWorktree { branch } => {
            match shell.ipc_switch_worktree(&branch, cx) {
                Ok(message) => ipc::IpcResponse::Ok { message },
                Err(message) => ipc::IpcResponse::Error { message },
            }
        }
        ipc::IpcRequest::ListRunConfigs => {
            let items = shell
                .ipc_list_run_configs()
                .into_iter()
                .map(|c| ipc::IpcRunConfig {
                    name: c.name,
                    kind: c.kind.to_owned(),
                    working_dir: c.working_dir,
                    task: c.task,
                })
                .collect();
            ipc::IpcResponse::RunConfigs { items }
        }
        ipc::IpcRequest::RunTests { target } => ipc::IpcResponse::Ok {
            message: shell.ipc_run_tests(target.as_deref(), cx),
        },
        ipc::IpcRequest::ListDataSources => {
            let items = shell
                .ipc_list_datasources()
                .into_iter()
                .map(|d| ipc::IpcDataSource {
                    id: d.id,
                    name: d.name,
                    engine: d.engine,
                    environment: d.environment,
                    read_only: d.read_only,
                    connected: d.connected,
                    schemas: d.schemas,
                })
                .collect();
            ipc::IpcResponse::DataSources { items }
        }
        ipc::IpcRequest::GetSchemaDdl { datasource, table } => {
            match shell.ipc_get_schema_ddl(&datasource, table.as_deref()) {
                Ok(ddl) => ipc::IpcResponse::SchemaDdl { ddl },
                Err(message) => ipc::IpcResponse::Error { message },
            }
        }
        ipc::IpcRequest::RenameSymbol {
            path,
            old_name,
            new_name,
            apply,
        } => match shell.ipc_rename_symbol(&path, &old_name, &new_name, apply, cx) {
            Ok(message) => ipc::IpcResponse::Ok { message },
            Err(message) => ipc::IpcResponse::Error { message },
        },
        ipc::IpcRequest::DebugState => {
            let state = shell.ipc_debug_state();
            ipc::IpcResponse::DebugState {
                state: ipc::IpcDebugStateDto {
                    status: state.status,
                    frames: state
                        .frames
                        .into_iter()
                        .map(|f| ipc::IpcDebugFrameDto {
                            name: f.name,
                            file: f.file,
                            line: f.line,
                        })
                        .collect(),
                    variables: state
                        .variables
                        .into_iter()
                        .map(|v| ipc::IpcDebugVariableDto {
                            name: v.name,
                            value: v.value,
                            type_name: v.type_name,
                        })
                        .collect(),
                },
            }
        }
        ipc::IpcRequest::ReviewComments => {
            let items = shell
                .ipc_review_comments()
                .into_iter()
                .map(|c| ipc::IpcReviewCommentDto {
                    path: c.path,
                    location: c.location,
                    body: c.body,
                    excerpt: c.excerpt,
                    stale: c.stale,
                })
                .collect();
            ipc::IpcResponse::ReviewComments { items }
        }
        ipc::IpcRequest::RunReadOnlySql { datasource, sql } => {
            match shell.ipc_run_readonly_sql(&datasource, &sql, cx) {
                Ok(message) => ipc::IpcResponse::Ok { message },
                Err(message) => ipc::IpcResponse::Error { message },
            }
        }
        ipc::IpcRequest::FindSymbol { query, limit } => ipc::IpcResponse::Symbols {
            items: map_symbol_matches(shell.ipc_find_symbol(&query, limit)),
        },
        ipc::IpcRequest::FindReferences { symbol, limit } => ipc::IpcResponse::Symbols {
            items: map_symbol_matches(shell.ipc_find_references(&symbol, limit)),
        },
        ipc::IpcRequest::GoToDefinition { symbol } => ipc::IpcResponse::Symbols {
            items: map_symbol_matches(shell.ipc_go_to_definition(&symbol)),
        },
    }
}

fn map_symbol_matches(items: Vec<kova_ui::IpcSymbolMatch>) -> Vec<ipc::IpcSymbolMatchDto> {
    items
        .into_iter()
        .map(|m| ipc::IpcSymbolMatchDto {
            name: m.name,
            kind: m.kind,
            file: m.file,
            line: m.line,
            col: m.col,
            preview: m.preview,
        })
        .collect()
}

fn apply_worktree_app_event(
    shell: &mut WorkspaceShell,
    event: AppEvent,
    cx: &mut gpui::Context<'_, WorkspaceShell>,
) {
    match event {
        AppEvent::WorktreeBarUpdated(snapshot) => {
            shell.apply_worktree_bar_snapshot(snapshot, cx);
        }
        AppEvent::BlockedQueueUpdated(snapshot) => {
            shell.apply_blocked_queue_snapshot(snapshot, cx);
        }
        AppEvent::FinishOperationCompleted(result) => {
            shell.apply_finish_result(&result, cx);
        }
        AppEvent::AgentHandoffCompleted(result) => {
            shell.apply_agent_handoff_result(result, cx);
        }
        _ => {}
    }
}

/// Finds an existing open [`WorkspaceShell`] window bound to `root` (canonicalized).
///
/// Reads cached project roots from [`AppHostState::registry`] rather than calling
/// `WindowHandle::read_with`, so it never panics when a window is on GPUI's update stack.
pub(crate) fn find_window_by_project_root(
    root: &Path,
    cx: &mut App,
) -> Option<WindowHandle<WorkspaceShell>> {
    prune_closed_windows(cx);
    let entries: Vec<(WindowHandle<WorkspaceShell>, Option<PathBuf>)> = cx
        .global::<AppHostState>()
        .registry
        .slots()
        .iter()
        .map(|slot| (slot.window, slot.project_root.clone()))
        .collect();
    find_matching_window_id(root, entries)
}

#[allow(
    clippy::too_many_lines,
    reason = "central match dispatching every ProcessEvent variant from host workers to GPUI windows"
)]
fn handle_process_event(event: ProcessEvent, cx: &mut App) {
    prune_closed_windows(cx);
    let windows: Vec<WindowHandle<WorkspaceShell>> = cx
        .global::<AppHostState>()
        .registry
        .slots()
        .iter()
        .map(|s| s.window)
        .collect();

    match event {
        ProcessEvent::Theme(ThemeWatchEvent::ThemeChanged(theme)) => {
            kova_ui::apply_live_theme(theme, cx);
            for window in windows {
                drop(window.update(cx, |shell, _, cx| {
                    shell.clear_notice(cx);
                    cx.notify();
                }));
            }
        }
        ProcessEvent::Theme(ThemeWatchEvent::ConfigReloaded) => {
            for window in windows {
                drop(window.update(cx, |shell, _, cx| shell.clear_notice(cx)));
            }
        }
        ProcessEvent::Theme(ThemeWatchEvent::Warning(message)) => {
            for window in windows {
                drop(window.update(cx, |shell, _, cx| {
                    shell.set_notice(StatusKind::Warning, message.clone(), cx);
                }));
            }
        }
        ProcessEvent::Theme(ThemeWatchEvent::Settings(source)) => {
            let settings = updater::settings_from_source(&source);
            for window in windows {
                drop(window.update(cx, |shell, _, cx| {
                    shell.update_settings_source(source.clone(), cx);
                }));
            }
            updater::maybe_start_auto_check(&settings, cx);
        }
        ProcessEvent::Theme(ThemeWatchEvent::SettingsInvalid(message)) => {
            for window in windows {
                drop(window.update(cx, |shell, _, cx| {
                    shell.report_settings_error(message.clone(), cx);
                }));
            }
        }
        ProcessEvent::ConfigUnavailable(message) => {
            let notice = format!("Live config reload unavailable: {message}");
            for window in windows {
                drop(window.update(cx, |shell, _, cx| {
                    shell.set_notice(StatusKind::Warning, notice.clone(), cx);
                }));
            }
        }
        ProcessEvent::RecentProjects(Ok(recent)) => menus::broadcast_recent_projects(recent, cx),
        ProcessEvent::StartupProjectResolved {
            recent,
            target_root,
            missing_notice,
        } => handle_startup_project_resolved(recent, target_root, missing_notice, &windows, cx),
        ProcessEvent::RecentProjects(Err(message)) => {
            if let Some((window, _)) = resolve_target_window(cx) {
                drop(window.update(cx, |shell, _, cx| {
                    shell.set_notice(
                        StatusKind::Warning,
                        format!("Recent Projects unavailable: {message}"),
                        cx,
                    );
                }));
            }
        }
        ProcessEvent::ProjectHost(command) => handle_project_host_command(command, cx),
        ProcessEvent::WindowProjectChanged { window_id, root } => {
            handle_window_project_changed(window_id, &root, cx);
        }
        ProcessEvent::UpdateHost(command) => updater::handle_update_command(command, cx),
        ProcessEvent::UpdateWorker(worker_event) => updater::handle_worker_event(worker_event, cx),
        ProcessEvent::WorktreeHost {
            source_window,
            command,
        } => handle_worktree_host_command(source_window, command, cx),
        ProcessEvent::MiniHerdrHost {
            source_window,
            command,
        } => handle_mini_herdr_host_command(source_window, command, cx),
        ProcessEvent::AgentHandoff {
            source_window,
            command,
        } => handle_agent_handoff_command(source_window, &command, cx),
        ProcessEvent::BatchReviewHost {
            source_window,
            command,
        } => handle_batch_review_host_command(source_window, command, cx),
        ProcessEvent::WorktreeBarRefreshed {
            project_id,
            project_root,
            entries,
        } => handle_worktree_bar_refreshed(&project_id, &project_root, entries, cx),
        ProcessEvent::WorktreeCleanupFinished {
            source_window,
            project_root,
            project_id,
            message,
            is_error,
        } => handle_worktree_cleanup_finished(
            source_window,
            &project_root,
            project_id,
            message,
            is_error,
            cx,
        ),
    }
}

fn handle_startup_project_resolved(
    recent: Vec<kova_core::RecentProject>,
    target_root: Option<PathBuf>,
    missing_notice: Option<String>,
    windows: &[WindowHandle<WorkspaceShell>],
    cx: &mut App,
) {
    menus::broadcast_recent_projects(recent, cx);
    if cx.global::<AppHostState>().exit_after_first_frame {
        return;
    }
    let Some(window) = windows.first().copied() else {
        return;
    };
    if let Some(notice) = &missing_notice {
        drop(window.update(cx, |shell, _, cx| {
            shell.set_notice(StatusKind::Warning, notice.clone(), cx);
        }));
    }
    let Some(root) = target_root else {
        return;
    };
    let should_auto_open = window
        .read_with(cx, |shell, _| {
            shell.project().root().is_none() && !shell.has_dirty_documents()
        })
        .unwrap_or(false);
    if !should_auto_open {
        return;
    }
    let outcome = window
        .update(cx, |shell, window, cx| {
            shell.request_open_project(root, window, cx)
        })
        .ok();
    if matches!(
        outcome,
        Some(kova_ui::OpenProjectRequestOutcome::SwitchedImmediately)
    ) && let Some(notice) = missing_notice
    {
        // `execute_project_switch` clears the notice, so keep the fallback warning visible.
        drop(window.update(cx, |shell, _, cx| {
            shell.set_notice(StatusKind::Warning, notice, cx);
        }));
    }
}

pub(crate) fn handle_project_host_command(command: ProjectHostCommand, cx: &mut App) {
    let (runtime, process_tx, config_dir, session_writer) = {
        let host = cx.global::<AppHostState>();
        (
            host.runtime.clone(),
            host.process_tx.clone(),
            host.config_dir_override.clone(),
            host.session_writer.clone(),
        )
    };
    match command {
        ProjectHostCommand::RecordRecent(root) => {
            menus::spawn_recent_update_with_config(
                &runtime,
                &process_tx,
                menus::RecentProjectsUpdate::Record(root),
                config_dir,
            );
        }
        ProjectHostCommand::RemoveRecent(root) => {
            menus::spawn_recent_update_with_config(
                &runtime,
                &process_tx,
                menus::RecentProjectsUpdate::Remove(root),
                config_dir,
            );
        }
        ProjectHostCommand::OpenNewWindow(root) => {
            if !root.is_dir() {
                menus::spawn_recent_update_with_config(
                    &runtime,
                    &process_tx,
                    menus::RecentProjectsUpdate::Remove(root.clone()),
                    config_dir,
                );
                if let Some((window, _)) = resolve_target_window(cx) {
                    drop(window.update(cx, |shell, _, cx| {
                        shell.set_notice(
                            StatusKind::Error,
                            format!("Cannot open project: {} is not a directory", root.display()),
                            cx,
                        );
                    }));
                }
                return;
            }
            if let Some(existing) = find_window_by_project_root(&root, cx) {
                drop(existing.update(cx, |_, window, _| window.activate_window()));
                menus::spawn_recent_update_with_config(
                    &runtime,
                    &process_tx,
                    menus::RecentProjectsUpdate::Record(root),
                    config_dir,
                );
                return;
            }
            if let Err(err) = open_workspace_window(Some(root.clone()), cx) {
                write_stderr(&format!("failed to open Kova window: {err}"));
                return;
            }
            menus::spawn_recent_update_with_config(
                &runtime,
                &process_tx,
                menus::RecentProjectsUpdate::Record(root),
                config_dir,
            );
        }
        ProjectHostCommand::LoadSession(root) => {
            let Some(window) = find_window_by_project_root(&root, cx) else {
                return;
            };
            let Some(events_tx) = cx
                .global::<AppHostState>()
                .registry
                .slot_for(window.window_id())
                .map(|slot| slot.events_tx.clone())
            else {
                return;
            };
            runtime.spawn(async move {
                let Ok(paths) = theme_watch::resolve_paths(config_dir.as_deref()) else {
                    return;
                };
                if let Ok(payload) = load_session_for_project(paths, root).await {
                    drop(events_tx.send(AppEvent::SessionRestored {
                        root: payload.root,
                        session: payload.session,
                        loaded_tabs: payload.loaded_tabs,
                        apply_expanded_dirs: payload.apply_expanded_dirs,
                        warning: payload.warning,
                    }));
                }
            });
        }
        ProjectHostCommand::SaveSession(session) => {
            session_writer.enqueue(session);
        }
    }
}

async fn pump_window_events(
    window: WindowHandle<WorkspaceShell>,
    mut events_rx: mpsc::UnboundedReceiver<AppEvent>,
    cx: &mut AsyncApp,
) {
    while let Some(event) = events_rx.recv().await {
        let applied = window.update(cx, |shell, window, cx| {
            handle_app_event(shell, event, window, cx);
        });
        if applied.is_err() {
            break;
        }
    }
    cx.update(|cx| {
        cx.global_mut::<AppHostState>()
            .registry
            .remove(window.window_id());
    })
    .ok();
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal process event loop wiring channels and startup probe flag"
)]
async fn pump_process_events(
    first_frame: oneshot::Receiver<()>,
    runtime: Handle,
    request: LaunchRequest,
    exit_after_first_frame: bool,
    process_tx: mpsc::UnboundedSender<ProcessEvent>,
    mut process_rx: mpsc::UnboundedReceiver<ProcessEvent>,
    initial_window_events: mpsc::UnboundedSender<AppEvent>,
    cx: &mut AsyncApp,
) {
    if first_frame.await.is_err() {
        return;
    }
    spawn_background_work(
        &runtime,
        request,
        exit_after_first_frame,
        &process_tx,
        &initial_window_events,
    );
    drop(process_tx);
    drop(initial_window_events);
    while let Some(event) = process_rx.recv().await {
        if cx.update(|cx| handle_process_event(event, cx)).is_err() {
            break;
        }
    }
}

fn window_project_host_sink(
    process_tx: mpsc::UnboundedSender<ProcessEvent>,
    window_id: Arc<OnceLock<WindowId>>,
) -> ProjectHostSink {
    Arc::new(move |cmd| {
        if let ProjectHostCommand::RecordRecent(ref root) = cmd
            && let Some(&id) = window_id.get()
        {
            drop(process_tx.send(ProcessEvent::WindowProjectChanged {
                window_id: id,
                root: root.clone(),
            }));
        }
        drop(process_tx.send(ProcessEvent::ProjectHost(cmd)));
    })
}

fn window_worktree_host_sink(
    process_tx: mpsc::UnboundedSender<ProcessEvent>,
    window_id: Arc<OnceLock<WindowId>>,
) -> WorktreeHostSink {
    Arc::new(move |command| {
        drop(process_tx.send(ProcessEvent::WorktreeHost {
            source_window: window_id.get().copied(),
            command,
        }));
    })
}

fn window_mini_herdr_host_sink(
    process_tx: mpsc::UnboundedSender<ProcessEvent>,
    window_id: Arc<OnceLock<WindowId>>,
) -> MiniHerdrHostSink {
    Arc::new(move |command| {
        drop(process_tx.send(ProcessEvent::MiniHerdrHost {
            source_window: window_id.get().copied(),
            command,
        }));
    })
}

fn window_agent_handoff_sink(
    process_tx: mpsc::UnboundedSender<ProcessEvent>,
    window_id: Arc<OnceLock<WindowId>>,
) -> AgentHandoffSink {
    Arc::new(move |command| {
        drop(process_tx.send(ProcessEvent::AgentHandoff {
            source_window: window_id.get().copied(),
            command,
        }));
    })
}

fn handle_agent_handoff_command(
    source_window: Option<WindowId>,
    command: &AgentHandoffCommand,
    cx: &mut App,
) {
    let outcome = cx
        .global::<AppHostState>()
        .worktree_coordinator
        .dispatch_agent_handoff(command);
    let ui_result = agent_handoff::to_ui_result(command, &outcome);
    let target_window = source_window
        .and_then(|id| {
            cx.global::<AppHostState>()
                .registry
                .slots()
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.window)
        })
        .or_else(|| resolve_target_window(cx).map(|(w, _)| w));
    if let Some(window) = target_window {
        drop(window.update(cx, |shell, _, cx| {
            shell.apply_agent_handoff_result(ui_result, cx);
        }));
    }
}

fn window_batch_review_host_sink(
    process_tx: mpsc::UnboundedSender<ProcessEvent>,
    window_id: Arc<OnceLock<WindowId>>,
) -> BatchReviewHostSink {
    Arc::new(move |command| {
        drop(process_tx.send(ProcessEvent::BatchReviewHost {
            source_window: window_id.get().copied(),
            command,
        }));
    })
}

fn handle_batch_review_host_command(
    source_window: Option<WindowId>,
    command: BatchReviewHostCommand,
    cx: &mut App,
) {
    let outcome = cx
        .global::<AppHostState>()
        .worktree_coordinator
        .handle_batch_review_command(command);
    let target_window = source_window
        .and_then(|id| {
            cx.global::<AppHostState>()
                .registry
                .slots()
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.window)
        })
        .or_else(|| resolve_target_window(cx).map(|(w, _)| w));
    if let Some(window) = target_window {
        drop(window.update(cx, |shell, _, cx| {
            shell.apply_batch_review_handoff_outcome(&outcome, cx);
        }));
    }
}

fn handle_mini_herdr_host_command(
    source_window: Option<WindowId>,
    command: MiniHerdrHostCommand,
    cx: &mut App,
) {
    let outcome = cx
        .global_mut::<AppHostState>()
        .worktree_coordinator
        .handle_mini_herdr_command(command);

    let resolve_window = |project_root: Option<&Path>, cx: &mut App| {
        project_root
            .and_then(|root| find_window_by_project_root(root, cx))
            .or_else(|| {
                source_window
                    .and_then(|id| {
                        cx.global::<AppHostState>()
                            .registry
                            .slots()
                            .iter()
                            .find(|s| s.id == id)
                            .map(|s| s.window)
                    })
                    .or_else(|| resolve_target_window(cx).map(|(w, _)| w))
            })
    };

    match outcome {
        Ok(worktree_ui::MiniHerdrDispatchOutcome::SessionLaunchRequested { active, .. }) => {
            if let Some(window) = resolve_window(Some(&active.project_root), cx) {
                drop(window.update(cx, |shell, window, cx| {
                    shell.activate_worktree_context(&active, window, cx);
                    shell.open_mini_herdr(cx);
                }));
            }
        }
        Ok(worktree_ui::MiniHerdrDispatchOutcome::BlockedResolved {
            project_id,
            worktree_id,
            session_id,
            next_lifecycle,
            blocked_snapshot,
            ..
        }) => {
            let key = kova_core::WorktreeContextKey::new(project_id, worktree_id);
            let windows: Vec<WindowHandle<WorkspaceShell>> = cx
                .global::<AppHostState>()
                .registry
                .slots()
                .iter()
                .map(|s| s.window)
                .collect();
            for window in windows {
                let k = key.clone();
                let sid = session_id.clone();
                let lifecycle = next_lifecycle.clone();
                drop(window.update(cx, |shell, _, cx| {
                    shell.clear_mini_herdr_blocked(&k, &sid, lifecycle, cx);
                }));
            }
            broadcast_blocked_queue_snapshot(&blocked_snapshot, cx);
        }
        Ok(worktree_ui::MiniHerdrDispatchOutcome::OpenFileInWorktree {
            project_root,
            absolute_path,
            line,
            column,
            ..
        }) => {
            if let Some(window) = resolve_window(Some(&project_root), cx) {
                let target_line = line.saturating_sub(1);
                let target_col = column.saturating_sub(1);
                drop(window.update(cx, |shell, window, cx| {
                    shell.open_path(&absolute_path, Some((target_line, target_col)), window, cx);
                }));
            }
        }
        Ok(
            worktree_ui::MiniHerdrDispatchOutcome::PromptSent { .. }
            | worktree_ui::MiniHerdrDispatchOutcome::InterruptRequested { .. },
        ) => {}
        Err(err) => {
            if let Some(window) = resolve_window(None, cx) {
                drop(window.update(cx, |shell, _, cx| {
                    shell.set_notice(StatusKind::Error, err.to_string(), cx);
                }));
            }
        }
    }
}

fn resolve_worktree_window(
    source_window: Option<WindowId>,
    project_root: &Path,
    cx: &mut App,
) -> Option<WindowHandle<WorkspaceShell>> {
    find_window_by_project_root(project_root, cx).or_else(|| {
        source_window
            .and_then(|id| {
                cx.global::<AppHostState>()
                    .registry
                    .slots()
                    .iter()
                    .find(|s| s.id == id)
                    .map(|s| s.window)
            })
            .or_else(|| resolve_target_window(cx).map(|(w, _)| w))
    })
}

fn dispatch_async_single_worktree_cleanup(
    source_window: Option<WindowId>,
    project_id: &kova_core::ProjectId,
    worktree_id: &kova_core::WorktreeId,
    cx: &mut App,
) {
    let detached = cx
        .global_mut::<AppHostState>()
        .worktree_coordinator
        .detach_worktree_for_async_cleanup(project_id, worktree_id);
    let blocked_snapshot = cx
        .global::<AppHostState>()
        .worktree_coordinator
        .build_blocked_queue_snapshot();
    match detached {
        Ok(d) => {
            if let Some(window) = resolve_worktree_window(source_window, &d.project_root, cx) {
                drop(window.update(cx, |shell, window, cx| {
                    if let Some(active) = &d.active {
                        shell.activate_worktree_context(active, window, cx);
                    }
                    shell.apply_worktree_bar_snapshot(d.bar_snapshot, cx);
                    shell.set_notice(
                        StatusKind::Info,
                        format!("Removing worktree '{}'…", d.branch),
                        cx,
                    );
                }));
            }
            let (runtime, process_tx) = {
                let host = cx.global::<AppHostState>();
                (host.runtime.clone(), host.process_tx.clone())
            };
            let pid = project_id.clone();
            let branch = d.branch;
            let project_root = d.project_root;
            let target_root = d.target_root;
            drop(runtime.spawn_blocking(move || {
                let (message, is_error) =
                    match kova_tools::git::fast_remove_worktree_dirs(&project_root, &[target_root])
                    {
                        Ok(_) => (
                            format!("Removed worktree '{branch}' and pruned Git metadata"),
                            false,
                        ),
                        Err(err) => (format!("Failed to remove worktree '{branch}': {err}"), true),
                    };
                drop(process_tx.send(ProcessEvent::WorktreeCleanupFinished {
                    source_window,
                    project_root,
                    project_id: Some(pid),
                    message,
                    is_error,
                }));
            }));
        }
        Err(err) => {
            if let Some((window, _)) = resolve_target_window(cx) {
                drop(window.update(cx, |shell, _, cx| {
                    shell.set_notice(StatusKind::Error, err.to_string(), cx);
                }));
            }
        }
    }
    broadcast_blocked_queue_snapshot(&blocked_snapshot, cx);
}

fn dispatch_async_clean_all_worktrees(
    source_window: Option<WindowId>,
    project_root: PathBuf,
    cx: &mut App,
) {
    let detached = cx
        .global_mut::<AppHostState>()
        .worktree_coordinator
        .detach_all_linked_worktrees_for_async_cleanup(&project_root);
    let blocked_snapshot = cx
        .global::<AppHostState>()
        .worktree_coordinator
        .build_blocked_queue_snapshot();
    let project_id = if let Some(d) = detached {
        if let Some(window) = resolve_worktree_window(source_window, &d.main_root, cx) {
            drop(window.update(cx, |shell, window, cx| {
                if let Some(active) = &d.active {
                    shell.activate_worktree_context(active, window, cx);
                }
                shell.apply_worktree_bar_snapshot(d.bar_snapshot, cx);
                shell.set_notice(StatusKind::Info, "Cleaning all worktrees…".to_owned(), cx);
            }));
        }
        Some(d.project_id)
    } else {
        None
    };
    let (runtime, process_tx) = {
        let host = cx.global::<AppHostState>();
        (host.runtime.clone(), host.process_tx.clone())
    };
    drop(runtime.spawn_blocking(move || {
        let result = kova_tools::git::GitRepository::discover(&project_root).and_then(|repo| {
            let roots = repo.list_worktree_roots()?;
            let linked: Vec<PathBuf> = roots.into_iter().skip(1).collect();
            if linked.is_empty() {
                return Ok(0);
            }
            kova_tools::git::fast_remove_worktree_dirs(&project_root, &linked)
        });
        let (message, is_error) = match result {
            Ok(0) => ("No linked worktrees to clean".to_owned(), false),
            Ok(1) => ("Closed & cleaned 1 worktree".to_owned(), false),
            Ok(n) => (format!("Closed & cleaned {n} worktrees"), false),
            Err(err) => (format!("Failed to clean worktrees: {err}"), true),
        };
        drop(process_tx.send(ProcessEvent::WorktreeCleanupFinished {
            source_window,
            project_root,
            project_id,
            message,
            is_error,
        }));
    }));
    broadcast_blocked_queue_snapshot(&blocked_snapshot, cx);
}

#[allow(
    clippy::too_many_lines,
    reason = "routes worktree host commands between instant async cleanup paths and synchronous coordinator dispatch"
)]
fn handle_worktree_host_command(
    source_window: Option<WindowId>,
    command: WorktreeHostCommand,
    cx: &mut App,
) {
    if let WorktreeHostCommand::ExecuteFinish {
        ref project_id,
        ref worktree_id,
        kind: kova_ui::FinishActionKind::CleanupWorktree,
        confirm_dirty: true,
    } = command
    {
        dispatch_async_single_worktree_cleanup(source_window, project_id, worktree_id, cx);
        return;
    }

    if let WorktreeHostCommand::CleanAllWorktrees { project_root } = command {
        dispatch_async_clean_all_worktrees(source_window, project_root, cx);
        return;
    }

    let target_window_for = |project_root: &Path, cx: &mut App| {
        resolve_worktree_window(source_window, project_root, cx)
    };

    let outcome = cx
        .global_mut::<AppHostState>()
        .worktree_coordinator
        .handle_command(command);
    let blocked_snapshot = cx
        .global::<AppHostState>()
        .worktree_coordinator
        .build_blocked_queue_snapshot();

    match outcome {
        Ok(worktree_ui::WorktreeUiDispatchOutcome::Activated {
            active,
            bar_snapshot,
        }) => {
            if let Some(window) = target_window_for(&active.project_root, cx) {
                drop(window.update(cx, |shell, window, cx| {
                    shell.activate_worktree_context(&active, window, cx);
                    shell.apply_worktree_bar_snapshot(bar_snapshot, cx);
                }));
            }
            spawn_worktree_bar_refresh(active.project_id, active.project_root, cx);
        }
        Ok(worktree_ui::WorktreeUiDispatchOutcome::WorktreeCreated {
            active,
            bar_snapshot,
        }) => {
            if let Some(window) = target_window_for(&active.project_root, cx) {
                drop(window.update(cx, |shell, window, cx| {
                    shell.activate_worktree_context(&active, window, cx);
                    shell.apply_worktree_bar_snapshot(bar_snapshot, cx);
                }));
            }
        }
        Ok(worktree_ui::WorktreeUiDispatchOutcome::FocusTerminal { active }) => {
            if let Some(window) = target_window_for(&active.project_root, cx) {
                drop(window.update(cx, |shell, window, cx| {
                    shell.activate_worktree_context(&active, window, cx);
                    shell.open_mini_herdr(cx);
                }));
            }
        }
        Ok(worktree_ui::WorktreeUiDispatchOutcome::BlockedTargetActivated {
            active,
            session_id,
            bar_snapshot,
        }) => {
            if let Some(window) = target_window_for(&active.project_root, cx) {
                drop(window.update(cx, |shell, window, cx| {
                    window.activate_window();
                    shell.activate_worktree_context(&active, window, cx);
                    shell.apply_worktree_bar_snapshot(bar_snapshot, cx);
                    shell.focus_mini_herdr_session(&session_id, cx);
                }));
            }
        }
        Ok(worktree_ui::WorktreeUiDispatchOutcome::FinishCompleted {
            result,
            active,
            bar_snapshot,
        }) => {
            let root = active.as_ref().map(|a| a.project_root.as_path());
            let target = if let Some(r) = root {
                target_window_for(r, cx)
            } else {
                resolve_target_window(cx).map(|(w, _)| w)
            };
            if let Some(window) = target {
                drop(window.update(cx, |shell, window, cx| {
                    if let Some(active) = &active {
                        shell.activate_worktree_context(active, window, cx);
                    }
                    shell.apply_worktree_bar_snapshot(bar_snapshot, cx);
                    shell.apply_finish_result(&result, cx);
                }));
            }
        }
        Err(err) => {
            if let Some((window, _)) = resolve_target_window(cx) {
                drop(window.update(cx, |shell, _, cx| {
                    shell.set_notice(StatusKind::Error, err.to_string(), cx);
                }));
            }
        }
    }

    broadcast_blocked_queue_snapshot(&blocked_snapshot, cx);
}

fn handle_worktree_bar_refreshed(
    project_id: &kova_core::ProjectId,
    project_root: &Path,
    entries: Vec<kova_tools::git::WorktreeEntry>,
    cx: &mut App,
) {
    let snapshot = cx
        .global_mut::<AppHostState>()
        .worktree_coordinator
        .apply_refreshed_worktree_entries(project_id, entries)
        .ok();
    if let Some(snapshot) = snapshot
        && let Some(window) = find_window_by_project_root(project_root, cx)
    {
        drop(window.update(cx, |shell, _, cx| {
            shell.apply_worktree_bar_snapshot(snapshot, cx);
        }));
    }
}

fn handle_worktree_cleanup_finished(
    source_window: Option<WindowId>,
    project_root: &Path,
    project_id: Option<kova_core::ProjectId>,
    message: String,
    is_error: bool,
    cx: &mut App,
) {
    let target = find_window_by_project_root(project_root, cx).or_else(|| {
        source_window
            .and_then(|id| {
                cx.global::<AppHostState>()
                    .registry
                    .slots()
                    .iter()
                    .find(|s| s.id == id)
                    .map(|s| s.window)
            })
            .or_else(|| resolve_target_window(cx).map(|(w, _)| w))
    });
    if let Some(window) = target {
        let kind = if is_error {
            StatusKind::Error
        } else {
            StatusKind::Info
        };
        drop(window.update(cx, |shell, _, cx| {
            shell.set_notice(kind, message, cx);
        }));
    }
    if let Some(pid) = project_id {
        spawn_worktree_bar_refresh(pid, project_root.to_path_buf(), cx);
    }
}

fn spawn_worktree_bar_refresh(project_id: kova_core::ProjectId, project_root: PathBuf, cx: &App) {
    let (runtime, process_tx) = {
        let host = cx.global::<AppHostState>();
        (host.runtime.clone(), host.process_tx.clone())
    };
    drop(runtime.spawn_blocking(move || {
        let Ok(repo) = kova_tools::git::GitRepository::discover(&project_root) else {
            return;
        };
        let Ok(entries) = repo.list_worktrees() else {
            return;
        };
        drop(process_tx.send(ProcessEvent::WorktreeBarRefreshed {
            project_id,
            project_root,
            entries,
        }));
    }));
}

fn handle_window_project_changed(window_id: WindowId, root: &Path, cx: &mut App) {
    let target_window = {
        let host = cx.global_mut::<AppHostState>();
        host.registry
            .set_project_root(window_id, Some(root.to_path_buf()));
        host.registry.slot_for(window_id).map(|slot| slot.window)
    };
    if let Some(window) = target_window {
        sync_window_worktree_bar(window, root, cx);
    }
}

fn sync_window_worktree_bar(window: WindowHandle<WorkspaceShell>, root: &Path, cx: &mut App) {
    let opened = {
        let host = cx.global_mut::<AppHostState>();
        host.worktree_coordinator.open_project_fast(root).ok()
    };
    if let Some((project_id, cached_snapshot)) = opened {
        if let Some(snapshot) = cached_snapshot {
            drop(window.update(cx, |shell, _, cx| {
                shell.apply_worktree_bar_snapshot(snapshot, cx);
            }));
        }
        spawn_worktree_bar_refresh(project_id, root.to_path_buf(), cx);
    }
}

fn broadcast_blocked_queue_snapshot(snapshot: &BlockedQueueSnapshot, cx: &mut App) {
    let windows: Vec<WindowHandle<WorkspaceShell>> = cx
        .global::<AppHostState>()
        .registry
        .slots()
        .iter()
        .map(|s| s.window)
        .collect();
    for window in windows {
        let snap = snapshot.clone();
        drop(window.update(cx, |shell, _, cx| {
            shell.apply_blocked_queue_snapshot(snap, cx);
        }));
    }
}

fn attach_session_close_hook(
    window: &gpui::Window,
    shell_view: gpui::Entity<WorkspaceShell>,
    cx: &App,
) {
    window.on_window_should_close(cx, move |_, cx| {
        let session = {
            let shell = shell_view.read(cx);
            shell
                .can_persist_session()
                .then(|| shell.snapshot_session(cx))
                .flatten()
        };
        if let Some(session) = session {
            cx.global::<AppHostState>().session_writer.enqueue(session);
        }
        true
    });
}

/// Opens a new [`WorkspaceShell`] window bound to `project_root` with its own sinks and event
/// pump (`KOVA-054`).
///
/// # Errors
///
/// Returns GPUI's window creation error if the platform cannot open the window.
pub fn open_workspace_window(
    project_root: Option<PathBuf>,
    cx: &mut App,
) -> Result<WindowHandle<WorkspaceShell>, String> {
    let (runtime, process_tx) = {
        let host = cx.global::<AppHostState>();
        (host.runtime.clone(), host.process_tx.clone())
    };
    let (events_tx, events_rx) = mpsc::unbounded_channel::<AppEvent>();
    let source_window_id = Arc::new(OnceLock::new());
    let project_host_sink =
        window_project_host_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let worktree_host_sink =
        window_worktree_host_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let mini_herdr_host_sink =
        window_mini_herdr_host_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let agent_handoff_sink =
        window_agent_handoff_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let batch_review_host_sink =
        window_batch_review_host_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let update_host_sink: UpdateHostSink = Arc::new(move |cmd| {
        drop(process_tx.send(ProcessEvent::UpdateHost(cmd)));
    });

    let runtime_for_shell = runtime;
    let events_for_shell = events_tx.clone();
    let recent_projects = cx.global::<AppHostState>().recent_projects.clone();
    let update_state = cx
        .global::<AppHostState>()
        .update_controller
        .ui_state()
        .clone();
    let db_engine = Arc::clone(&cx.global::<AppHostState>().db_engine);
    let initial_project_root = project_root.clone();
    let window = cx
        .open_window(default_window_options(cx), move |window, cx| {
            cx.activate(true);
            let view = cx.new(move |cx| {
                let mut shell = WorkspaceShell::new(Instant::now(), cx);
                install_shell_sinks(
                    &mut shell,
                    &runtime_for_shell,
                    &events_for_shell,
                    &db_engine,
                    project_host_sink,
                    update_host_sink,
                    worktree_host_sink,
                    mini_herdr_host_sink,
                    agent_handoff_sink,
                );
                shell.set_batch_review_host_sink(batch_review_host_sink);
                shell.set_recent_projects(recent_projects, cx);
                shell.apply_update_state(update_state, false, cx);
                match project_root {
                    Some(root) => shell.with_project_root(root),
                    None => shell,
                }
            });
            attach_session_close_hook(window, view.clone(), cx);
            view
        })
        .map_err(|err| err.to_string())?;

    let _ = source_window_id.set(window.window_id());
    cx.global_mut::<AppHostState>().registry.register_with_root(
        window.window_id(),
        window,
        events_tx,
        initial_project_root.clone(),
    );
    if let Some(ref root) = initial_project_root {
        sync_window_worktree_bar(window, root, cx);
    }
    cx.spawn(async move |cx| {
        pump_window_events(window, events_rx, cx).await;
    })
    .detach();
    Ok(window)
}

/// Starts the Kova IDE GPUI application using a caller-supplied `process_start` timestamp.
pub fn run_with_options(process_start: Instant, options: AppLaunchOptions) -> ExitCode {
    run_cli(process_start, options, LaunchRequest::default())
}

/// Starts Kova with an explicit [`LaunchRequest`] parsed from the command line.
///
/// The window opens immediately with the built-in theme and an empty buffer; the CLI
/// file and `settings.toml` are loaded on the `tokio` runtime after the first frame.
pub fn run_cli(
    process_start: Instant,
    options: AppLaunchOptions,
    request: LaunchRequest,
) -> ExitCode {
    let runtime = match build_io_runtime() {
        Ok(runtime) => runtime,
        Err(err) => {
            write_stderr(&format!("failed to start Kova I/O runtime: {err}"));
            return ExitCode::FAILURE;
        }
    };
    let runtime_handle = runtime.handle().clone();
    let session_writer =
        SessionWriteHandle::start(&runtime_handle, request.config_dir_override.clone());
    let session_writer_for_app = session_writer.clone();
    let (process_tx, process_rx) = mpsc::unbounded_channel::<ProcessEvent>();
    let (events_tx, events_rx) = mpsc::unbounded_channel::<AppEvent>();
    let (first_frame_tx, first_frame_rx) = oneshot::channel::<()>();

    let report_cell = Arc::new(OnceLock::<StartupMetrics>::new());
    let report_for_shell = Arc::clone(&report_cell);

    let probe_printed = Arc::new(AtomicBool::new(false));
    let probe_printed_for_shell = Arc::clone(&probe_printed);

    let open_failed = Arc::new(AtomicBool::new(false));
    let open_failed_for_app = Arc::clone(&open_failed);

    let project_root = request.project_root.clone();
    let runtime_for_flush = runtime_handle.clone();

    Application::new().run(move |cx: &mut App| {
        launch_initial_app(
            cx,
            process_start,
            options,
            request,
            runtime_handle,
            session_writer_for_app,
            process_tx,
            process_rx,
            events_tx,
            events_rx,
            first_frame_tx,
            first_frame_rx,
            report_for_shell,
            probe_printed_for_shell,
            &open_failed_for_app,
            project_root,
        );
    });

    if !options.exit_after_first_frame {
        session_writer.flush_blocking(&runtime_for_flush);
    }

    // Background tasks are cancelled; pending writes finish on their own blocking threads.
    runtime.shutdown_timeout(Duration::from_secs(2));

    finalize_launch(
        options,
        open_failed.load(Ordering::Acquire),
        report_cell.get(),
        &probe_printed,
    )
}

fn init_app_globals(
    cx: &mut App,
    runtime_handle: &Handle,
    process_tx: &mpsc::UnboundedSender<ProcessEvent>,
    options: AppLaunchOptions,
    config_dir_override: Option<PathBuf>,
    session_writer: SessionWriteHandle,
) {
    cx.set_global(KovaTheme::islands_dark());
    kova_ui::editor::actions::bind_default_keys(cx);
    kova_ui::git::bind_default_keys(cx);

    let paths = config_dir_override
        .as_ref()
        .map_or_else(KovaPaths::resolve, |dir| {
            KovaPaths::from_roots(dir.clone(), dir.join("data"), dir.join("cache"))
        })
        .unwrap_or_else(|_| {
            let base = std::env::temp_dir().join("kova");
            KovaPaths::from_roots(base.join("config"), base.join("data"), base.join("cache"))
                .unwrap_or_else(|_| unreachable!("temp_dir paths are absolute"))
        });
    let db_engine = Arc::new(
        kova_tools::db::DatabaseEngine::from_paths(&paths)
            .unwrap_or_else(|_| kova_tools::db::DatabaseEngine::in_memory()),
    );
    cx.set_global(AppHostState {
        runtime: runtime_handle.clone(),
        process_tx: process_tx.clone(),
        registry: WindowRegistry::new(),
        recent_projects: Vec::new(),
        exit_after_first_frame: options.exit_after_first_frame,
        config_dir_override,
        session_writer,
        update_controller: updater::UpdateController::new(),
        worktree_coordinator: worktree_ui::WorktreeUiCoordinator::new(
            kova_core::WorkspaceContexts::default(),
            paths,
        ),
        db_engine,
    });

    cx.on_window_closed(|cx| {
        prune_closed_windows(cx);
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();

    register_app_quit_session_flush(cx);

    menus::install(cx);
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal startup wiring bundling channels and startup probe cells"
)]
fn launch_initial_app(
    cx: &mut App,
    process_start: Instant,
    options: AppLaunchOptions,
    request: LaunchRequest,
    runtime_handle: Handle,
    session_writer: SessionWriteHandle,
    process_tx: mpsc::UnboundedSender<ProcessEvent>,
    process_rx: mpsc::UnboundedReceiver<ProcessEvent>,
    events_tx: mpsc::UnboundedSender<AppEvent>,
    events_rx: mpsc::UnboundedReceiver<AppEvent>,
    first_frame_tx: oneshot::Sender<()>,
    first_frame_rx: oneshot::Receiver<()>,
    report_for_shell: Arc<OnceLock<StartupMetrics>>,
    probe_printed_for_shell: Arc<AtomicBool>,
    open_failed_for_app: &Arc<AtomicBool>,
    project_root: Option<PathBuf>,
) {
    init_app_globals(
        cx,
        &runtime_handle,
        &process_tx,
        options,
        request.config_dir_override.clone(),
        session_writer,
    );

    let runtime_for_shell = runtime_handle.clone();
    let events_for_shell = events_tx.clone();
    let source_window_id = Arc::new(OnceLock::new());
    let project_host_sink =
        window_project_host_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let worktree_host_sink =
        window_worktree_host_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let mini_herdr_host_sink =
        window_mini_herdr_host_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let agent_handoff_sink =
        window_agent_handoff_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let batch_review_host_sink =
        window_batch_review_host_sink(process_tx.clone(), Arc::clone(&source_window_id));
    let process_for_updates = process_tx.clone();
    let update_host_sink: UpdateHostSink = Arc::new(move |cmd| {
        drop(process_for_updates.send(ProcessEvent::UpdateHost(cmd)));
    });
    let db_engine = Arc::clone(&cx.global::<AppHostState>().db_engine);
    let initial_project_root = project_root.clone();

    let open_result = cx.open_window(default_window_options(cx), move |window, cx| {
        cx.activate(true);
        let view = cx.new(move |cx| {
            let mut shell = WorkspaceShell::with_probe(
                process_start,
                options.exit_after_first_frame,
                Some(Box::new(move |metrics| {
                    handle_first_frame_report(
                        metrics,
                        options,
                        &report_for_shell,
                        &probe_printed_for_shell,
                    );
                    let _ = first_frame_tx.send(());
                })),
                cx,
            );
            install_shell_sinks(
                &mut shell,
                &runtime_for_shell,
                &events_for_shell,
                &db_engine,
                project_host_sink,
                update_host_sink,
                worktree_host_sink,
                mini_herdr_host_sink,
                agent_handoff_sink,
            );
            shell.set_batch_review_host_sink(batch_review_host_sink);
            match project_root {
                Some(root) => shell.with_project_root(root),
                None => shell,
            }
        });
        attach_session_close_hook(window, view.clone(), cx);
        view
    });

    match open_result {
        Ok(window) => {
            let _ = source_window_id.set(window.window_id());
            cx.global_mut::<AppHostState>().registry.register_with_root(
                window.window_id(),
                window,
                events_tx.clone(),
                initial_project_root.clone(),
            );
            if let Some(ref root) = initial_project_root {
                sync_window_worktree_bar(window, root, cx);
            }
            cx.spawn(async move |cx| {
                pump_window_events(window, events_rx, cx).await;
            })
            .detach();
            cx.spawn(async move |cx| {
                pump_process_events(
                    first_frame_rx,
                    runtime_handle,
                    request,
                    options.exit_after_first_frame,
                    process_tx,
                    process_rx,
                    events_tx,
                    cx,
                )
                .await;
            })
            .detach();
        }
        Err(err) => report_open_window_failure(open_failed_for_app, &err, cx),
    }
}

fn report_open_window_failure(
    open_failed_for_app: &AtomicBool,
    err: &dyn std::fmt::Display,
    _cx: &mut App,
) {
    open_failed_for_app.store(true, Ordering::Release);
    write_stderr(&format!("failed to open Kova window: {err}"));
    #[cfg(target_os = "macos")]
    {
        #[allow(
            clippy::exit,
            reason = "NSApplication::terminate on macOS exits with 0 and never returns to run_with_options"
        )]
        std::process::exit(1);
    }
    #[cfg(not(target_os = "macos"))]
    _cx.quit();
}

fn register_app_quit_session_flush(cx: &mut App) {
    cx.on_app_quit(|cx| {
        let sessions: Vec<kova_core::WorkspaceSession> = {
            let host = cx.global::<AppHostState>();
            host.registry
                .slots()
                .iter()
                .filter_map(|slot| {
                    slot.window
                        .read_with(cx, |shell, cx| {
                            shell
                                .can_persist_session()
                                .then(|| shell.snapshot_session(cx))
                                .flatten()
                        })
                        .ok()
                        .flatten()
                })
                .collect()
        };
        let (runtime, writer, skip_flush) = {
            let host = cx.global::<AppHostState>();
            (
                host.runtime.clone(),
                host.session_writer.clone(),
                host.exit_after_first_frame,
            )
        };
        for session in sessions {
            writer.enqueue(session);
        }
        async move {
            if !skip_flush {
                drop(writer.flush_async(&runtime).await);
            }
        }
    })
    .detach();
}

#[allow(
    clippy::too_many_arguments,
    reason = "central shell sink wiring receives one handle per independent host subsystem"
)]
fn install_shell_sinks(
    shell: &mut WorkspaceShell,
    runtime: &Handle,
    events: &mpsc::UnboundedSender<AppEvent>,
    db_engine: &Arc<kova_tools::db::DatabaseEngine>,
    project_host_sink: ProjectHostSink,
    update_host_sink: UpdateHostSink,
    worktree_host_sink: WorktreeHostSink,
    mini_herdr_host_sink: MiniHerdrHostSink,
    agent_handoff_sink: AgentHandoffSink,
) {
    shell.set_save_sink(save_sink(runtime.clone(), events.clone()));
    shell.set_database_sink(db_runtime::database_command_sink(
        Arc::clone(db_engine),
        runtime.clone(),
        events.clone(),
    ));
    shell.set_settings_sink(settings_write_sink(runtime, events.clone()));
    let sinks = test_runs::run_sinks(runtime.clone(), events.clone());
    shell.set_test_run_sink(sinks.test);
    shell.set_build_sink(sinks.build);
    shell.set_project_run_sink(sinks.project);
    shell.set_cancel_run_sink(sinks.cancel);
    shell.set_debug_sink(debug_sessions::debug_command_sink(
        runtime.clone(),
        events.clone(),
    ));
    let typescript_lsp = typescript_lsp::TypeScriptLanguageService::new(events.clone());
    shell.set_definition_sink(definition::definition_sink_with_typescript(
        runtime.clone(),
        events.clone(),
        typescript_lsp.clone(),
    ));
    shell.set_completion_sink(completion::completion_sink_with_typescript(
        runtime.clone(),
        events.clone(),
        typescript_lsp.clone(),
    ));
    let hover_backend = hover_doc::HoverDocBackend::new();
    shell.set_hover_doc_sink(hover_doc::hover_doc_sink_with_backend(
        runtime.clone(),
        events.clone(),
        hover_backend.clone(),
    ));
    shell.set_local_analysis_sink(diagnostics::local_analysis_sink_with_typescript(
        runtime.clone(),
        events.clone(),
        hover_backend,
        Some(typescript_lsp.clone()),
    ));
    shell.set_parameter_info_sink(parameter_info::parameter_info_sink(
        runtime.clone(),
        events.clone(),
    ));
    let (quick_fix_sink, quick_fix_execute_sink) =
        quick_fix::quick_fix_sinks(runtime, events, typescript_lsp);
    #[cfg(unix)]
    if let Ok(socket_path) = ipc::default_socket_path() {
        ipc::start_ipc_server(runtime, &socket_path, events.clone());
    }
    shell.set_quick_fix_sink(quick_fix_sink);
    shell.set_quick_fix_execute_sink(quick_fix_execute_sink);
    shell.set_project_host_sink(project_host_sink);
    shell.set_update_host_sink(update_host_sink);
    shell.set_worktree_host_sink(worktree_host_sink);
    shell.set_mini_herdr_host_sink(mini_herdr_host_sink);
    shell.set_agent_handoff_sink(agent_handoff_sink);
}

fn default_window_options(cx: &App) -> WindowOptions {
    let default_size = size(px(DEFAULT_WINDOW_WIDTH_PX), px(DEFAULT_WINDOW_HEIGHT_PX));
    let bounds = Bounds::centered(None, default_size, cx);

    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Kova".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(12.0), px(10.0))),
        }),
        focus: true,
        show: true,
        window_background: WindowBackgroundAppearance::Opaque,
        app_id: Some("dev.kova.ide".to_owned()),
        window_min_size: Some(size(px(MIN_WINDOW_WIDTH_PX), px(MIN_WINDOW_HEIGHT_PX))),
        ..Default::default()
    }
}

fn handle_first_frame_report(
    metrics: &StartupMetrics,
    options: AppLaunchOptions,
    report_cell: &OnceLock<StartupMetrics>,
    probe_printed: &AtomicBool,
) {
    drop(report_cell.set(metrics.clone()));
    if options.exit_after_first_frame && !probe_printed.swap(true, Ordering::AcqRel) {
        write_stdout(&metrics.format_probe_line());
    }
    if options.assert_budgets && !metrics.is_within_budgets() {
        write_stderr(&format!(
            "performance budget check failed: {}",
            metrics.format_probe_line()
        ));
        #[cfg(target_os = "macos")]
        if options.exit_after_first_frame {
            #[allow(
                clippy::exit,
                reason = "NSApplication::terminate on macOS exits with 0 and never returns to run_with_options"
            )]
            std::process::exit(1);
        }
    }
}

fn finalize_launch(
    options: AppLaunchOptions,
    open_failed: bool,
    report: Option<&StartupMetrics>,
    probe_printed: &AtomicBool,
) -> ExitCode {
    if open_failed {
        return ExitCode::FAILURE;
    }

    if options.exit_after_first_frame {
        if let Some(metrics) = report {
            if !probe_printed.swap(true, Ordering::AcqRel) {
                write_stdout(&metrics.format_probe_line());
            }
        } else {
            write_stderr("startup probe exited before first frame completed");
            return ExitCode::FAILURE;
        }
    }

    if options.assert_budgets && !report.is_some_and(StartupMetrics::is_within_budgets) {
        if let Some(metrics) = report {
            write_stderr(&format!(
                "performance budget check failed: {}",
                metrics.format_probe_line()
            ));
        }
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn write_stdout(line: &str) {
    let mut stdout = std::io::stdout().lock();
    drop(writeln!(stdout, "{line}"));
    drop(stdout.flush());
}

pub(crate) fn write_stderr(line: &str) {
    let mut stderr = std::io::stderr().lock();
    drop(writeln!(stderr, "{line}"));
    drop(stderr.flush());
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "test harness: failures must abort the test with context"
    )]

    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use kova_config::{KovaPaths, SettingUpdate, SettingsDocument};
    use kova_core::{
        OpenTabState, RecentProjectsStore, SessionLayoutState, WorkspaceSession,
        load_workspace_session_or_default,
    };
    use kova_ui::StartupMetrics;
    use kova_ui::settings::SettingsWriteRequest;
    use tempfile::TempDir;
    use tokio::sync::mpsc;

    use super::{
        AppEvent, AppLaunchOptions, CRATE_NAME, LaunchRequest, SessionWriteHandle, WindowRegistry,
        build_io_runtime, finalize_launch, find_matching_window_id, load_session_for_project,
        persist_workspace_session, resolve_startup_project, settings_write_sink,
        should_auto_open_startup_project,
    };
    use crate::cli::FileTarget;

    #[test]
    fn window_registry_tracks_resolves_and_prunes_closed_windows() {
        let mut reg: WindowRegistry<u64, &'static str, mpsc::UnboundedSender<AppEvent>> =
            WindowRegistry::new();
        assert!(reg.is_empty());

        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        reg.register(1, "win-1", tx1);
        reg.register(2, "win-2", tx2);
        assert_eq!(reg.len(), 2);

        // Active window takes precedence; unknown/None falls back to live window.
        assert_eq!(reg.resolve_target(Some(1)).map(|s| s.window), Some("win-1"));
        assert_eq!(reg.resolve_target(Some(2)).map(|s| s.window), Some("win-2"));
        assert_eq!(
            reg.resolve_target(Some(99)).map(|s| s.window),
            Some("win-2")
        );
        assert_eq!(reg.resolve_target(None).map(|s| s.window), Some("win-2"));

        // Per-window channels stay isolated.
        reg.slot_for(1)
            .expect("win-1")
            .events_tx
            .send(AppEvent::ConfigUnavailable("one".to_owned()))
            .expect("send 1");
        assert!(matches!(
            rx1.try_recv(),
            Ok(AppEvent::ConfigUnavailable(msg)) if msg == "one"
        ));
        assert!(rx2.try_recv().is_err());

        // Pruning closed window 1 keeps window 2 alive and resolvable.
        assert_eq!(reg.prune_with(|id| *id == 2), 1);
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.resolve_target(Some(1)).map(|s| s.window), Some("win-2"));

        reg.slot_for(2)
            .expect("win-2")
            .events_tx
            .send(AppEvent::ConfigUnavailable("two".to_owned()))
            .expect("send 2");
        assert!(matches!(
            rx2.try_recv(),
            Ok(AppEvent::ConfigUnavailable(msg)) if msg == "two"
        ));

        assert!(reg.remove(2).is_some());
        assert!(reg.is_empty());
        assert!(reg.resolve_target(None).is_none());
    }

    #[test]
    fn find_matching_window_id_canonicalizes_project_roots() {
        let temp = TempDir::new().expect("tempdir");
        let orders = temp.path().join("orders");
        let billing = temp.path().join("billing");
        std::fs::create_dir(&orders).expect("orders");
        std::fs::create_dir(&billing).expect("billing");

        let windows = vec![
            (10_u64, None),
            (20_u64, Some(orders.clone())),
            (30_u64, Some(billing.clone())),
        ];
        assert_eq!(
            find_matching_window_id(&orders.join("."), windows.clone()),
            Some(20)
        );
        assert_eq!(find_matching_window_id(&billing, windows.clone()), Some(30));
        assert_eq!(
            find_matching_window_id(&PathBuf::from("/nonexistent/other"), windows),
            None
        );
    }

    #[test]
    fn window_registry_tracks_project_roots_across_switches() {
        let temp = TempDir::new().expect("tempdir");
        let proj_a = temp.path().join("alpha");
        let proj_b = temp.path().join("beta");
        let proj_c = temp.path().join("gamma");
        std::fs::create_dir(&proj_a).expect("alpha");
        std::fs::create_dir(&proj_b).expect("beta");
        std::fs::create_dir(&proj_c).expect("gamma");

        let mut reg: WindowRegistry<u64, &'static str, mpsc::UnboundedSender<AppEvent>> =
            WindowRegistry::new();
        let (tx1, _rx1) = mpsc::unbounded_channel();
        let (tx2, _rx2) = mpsc::unbounded_channel();
        reg.register_with_root(1, "win-1", tx1, Some(proj_a.clone()));
        reg.register_with_root(2, "win-2", tx2, None);

        let entries = |r: &WindowRegistry<u64, &'static str, mpsc::UnboundedSender<AppEvent>>| {
            r.slots()
                .iter()
                .map(|slot| (slot.window, slot.project_root.clone()))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            find_matching_window_id(&proj_a.join("."), entries(&reg)),
            Some("win-1")
        );
        assert_eq!(find_matching_window_id(&proj_b, entries(&reg)), None);

        // Simulate A -> B -> A -> C switches on window 1 and B on window 2 without reading windows.
        assert!(reg.set_project_root(2, Some(proj_b.clone())));
        assert_eq!(
            find_matching_window_id(&proj_b, entries(&reg)),
            Some("win-2")
        );

        assert!(reg.set_project_root(1, Some(proj_b.clone())));
        assert!(reg.set_project_root(1, Some(proj_a.clone())));
        assert!(reg.set_project_root(1, Some(proj_c.clone())));
        assert_eq!(find_matching_window_id(&proj_a, entries(&reg)), None);
        assert_eq!(
            find_matching_window_id(&proj_c, entries(&reg)),
            Some("win-1")
        );
        assert!(!reg.set_project_root(999, Some(proj_a)));
    }

    #[test]
    fn settings_write_sink_persists_the_latest_document_with_comments() {
        let runtime = build_io_runtime().expect("runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = settings_write_sink(runtime.handle(), tx);

        let mut doc = SettingsDocument::from_toml_str("# keep\n[editor]\ntab_size = 4 # tabs\n")
            .expect("valid settings");
        for size in 2..=6_u8 {
            doc.set_setting(SettingUpdate::EditorTabSize(size))
                .expect("valid tab size");
            sink(SettingsWriteRequest {
                path: path.clone(),
                document: doc.clone(),
            });
        }

        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(event) = rx.recv().await {
                    if let AppEvent::SettingsWritten(result) = event {
                        result.expect("write succeeds");
                        let text = std::fs::read_to_string(&path).expect("written");
                        if text.contains("tab_size = 6") {
                            break;
                        }
                    }
                }
            })
            .await
            .expect("latest write lands");
        });
        assert_eq!(
            std::fs::read_to_string(&path).expect("written"),
            "# keep\n[editor]\ntab_size = 6 # tabs\n"
        );
    }

    #[test]
    fn crate_name_matches_manifest() {
        assert_eq!(CRATE_NAME, "kova_app");
    }

    #[test]
    fn inherits_workspace_license() {
        assert_eq!(env!("CARGO_PKG_LICENSE"), "MIT OR Apache-2.0");
    }

    #[test]
    fn launch_request_maps_a_directory_to_the_project_root() {
        let target = |path: &str| FileTarget {
            path: path.into(),
            line: None,
            column: None,
        };
        let dir = env!("CARGO_MANIFEST_DIR");
        let request = LaunchRequest::from_cli(Some(target(dir)), Some("/cfg".into()));
        assert_eq!(request.target, None);
        assert_eq!(request.project_root, Some(dir.into()));
        assert_eq!(request.config_dir_override, Some("/cfg".into()));

        let file = target("/definitely/not/a/kova/File.java");
        let request = LaunchRequest::from_cli(Some(file.clone()), None);
        assert_eq!(request.target, Some(file));
        assert_eq!(request.project_root, None);
        assert_eq!(
            LaunchRequest::from_cli(None, None),
            LaunchRequest::default()
        );
    }

    #[test]
    fn launch_options_default_to_interactive_mode() {
        let defaults = AppLaunchOptions::default();
        assert!(!defaults.exit_after_first_frame);
        assert!(!defaults.assert_budgets);
    }

    #[test]
    fn finalize_launch_enforces_probe_and_budget_contracts() {
        let printed = AtomicBool::new(true);
        let mut within = StartupMetrics::new();
        within.record_first_frame(Duration::from_millis(45), Some(48 * 1024 * 1024));

        let probe_assert = AppLaunchOptions {
            exit_after_first_frame: true,
            assert_budgets: true,
        };
        assert_eq!(
            finalize_launch(probe_assert, false, Some(&within), &printed),
            ExitCode::SUCCESS
        );
        assert_eq!(
            finalize_launch(probe_assert, true, Some(&within), &printed),
            ExitCode::FAILURE
        );
        assert_eq!(
            finalize_launch(probe_assert, false, None, &printed),
            ExitCode::FAILURE
        );

        let mut over_budget = StartupMetrics::new();
        over_budget.record_first_frame(Duration::from_millis(140), Some(48 * 1024 * 1024));
        assert_eq!(
            finalize_launch(probe_assert, false, Some(&over_budget), &printed),
            ExitCode::FAILURE
        );
    }

    fn isolated_paths(temp: &TempDir) -> KovaPaths {
        KovaPaths::from_roots(
            temp.path().join("config"),
            temp.path().join("data"),
            temp.path().join("cache"),
        )
        .expect("isolated temp paths are absolute")
    }

    #[test]
    fn resolve_startup_project_handles_empty_valid_missing_head_and_total_fallback() {
        let temp = TempDir::new().expect("tempdir");
        let paths = isolated_paths(&temp);

        // 1. Empty recent history -> None, no warning.
        let empty = resolve_startup_project(&paths);
        assert_eq!(empty.target_root, None);
        assert_eq!(empty.missing_notice, None);
        assert_eq!(empty.recent, Vec::new());

        // 2. Valid most-recent entry -> opens recent[0] without warning.
        let billing = temp.path().join("billing");
        let orders = temp.path().join("orders");
        std::fs::create_dir_all(&billing).expect("billing");
        std::fs::create_dir_all(&orders).expect("orders");
        let billing = billing.canonicalize().expect("canonical billing");
        let orders = orders.canonicalize().expect("canonical orders");

        let mut store = RecentProjectsStore::load(paths.clone());
        store.record(&billing).expect("record billing");
        store.record(&orders).expect("record orders");

        let valid = resolve_startup_project(&paths);
        assert_eq!(valid.target_root, Some(orders.clone()));
        assert_eq!(valid.missing_notice, None);
        assert_eq!(valid.recent.len(), 2);

        // 3. Deleted recent[0] -> removes vanished entry, warns, and falls back to recent[1].
        std::fs::remove_dir_all(&orders).expect("remove orders");
        let fallback = resolve_startup_project(&paths);
        assert_eq!(fallback.target_root, Some(billing.clone()));
        assert!(fallback.missing_notice.is_some());
        assert_eq!(fallback.recent.len(), 1);
        assert_eq!(fallback.recent[0].root, billing);

        let reloaded = RecentProjectsStore::load(paths.clone());
        assert_eq!(reloaded.entries().len(), 1);
        assert_eq!(reloaded.entries()[0].root, billing);

        // 4. Deleted remaining entry -> removes it, warns, and stays unloaded (None).
        std::fs::remove_dir_all(&billing).expect("remove billing");
        let all_gone = resolve_startup_project(&paths);
        assert_eq!(all_gone.target_root, None);
        assert!(all_gone.missing_notice.is_some());
        assert_eq!(all_gone.recent, Vec::new());
        assert_eq!(RecentProjectsStore::load(paths).entries(), Vec::new());
    }

    #[test]
    fn cli_arguments_and_probe_suppress_startup_auto_open() {
        let dir = env!("CARGO_MANIFEST_DIR");
        let file = FileTarget {
            path: "/tmp/Example.java".into(),
            line: Some(12),
            column: Some(4),
        };
        let dir_target = FileTarget {
            path: dir.into(),
            line: None,
            column: None,
        };

        assert!(should_auto_open_startup_project(
            &LaunchRequest::default(),
            false
        ));
        assert!(!should_auto_open_startup_project(
            &LaunchRequest::default(),
            true
        ));
        assert!(!should_auto_open_startup_project(
            &LaunchRequest::from_cli(Some(file), None),
            false
        ));
        assert!(!should_auto_open_startup_project(
            &LaunchRequest::from_cli(Some(dir_target), None),
            false
        ));
    }

    #[test]
    fn session_save_and_load_roundtrips_and_degrades_gracefully() {
        let runtime = build_io_runtime().expect("runtime");
        let omarchy = TempDir::new().expect("omarchy");
        let project = TempDir::new().expect("project");
        let paths = isolated_paths(&omarchy);

        std::fs::create_dir_all(project.path().join("src")).expect("src dir");
        std::fs::write(
            project.path().join("src/Main.java"),
            "class Main {\n    int x = 1;\n}\n",
        )
        .expect("Main.java");
        std::fs::write(
            project.path().join("src/Helper.java"),
            "class Helper {\n    int y = 2;\n}\n",
        )
        .expect("Helper.java");

        let mut session = WorkspaceSession::empty(project.path().to_path_buf(), String::new());
        session.open_tabs = vec![
            OpenTabState {
                rel_path: PathBuf::from("src/Main.java"),
                cursor_line: 1,
                cursor_column: 8,
                scroll_top_line: 0,
                pinned: false,
            },
            OpenTabState {
                rel_path: PathBuf::from("src/Helper.java"),
                cursor_line: 0,
                cursor_column: 6,
                scroll_top_line: 0,
                pinned: false,
            },
        ];
        session.active_tab_index = Some(1);
        session.expanded_dirs = BTreeSet::from([PathBuf::from("src")]);
        session.recent_files = vec![
            PathBuf::from("src/Helper.java"),
            PathBuf::from("src/Main.java"),
        ];
        session.layout = SessionLayoutState {
            focus_mode: false,
            left_sidebar_visible: true,
            active_left_tool: Some("commit".to_owned()),
            bottom_panel_visible: true,
            active_bottom_tool: Some("terminal".to_owned()),
        };

        let saved_path = persist_workspace_session(&paths, session).expect("persist");
        assert!(saved_path.is_file());

        let meta =
            kova_core::ProjectMetadata::inspect(project.path(), &paths).expect("inspect metadata");
        let (reloaded, warn) = load_workspace_session_or_default(&paths, &meta);
        assert_eq!(warn, None);
        assert_eq!(reloaded.open_tabs.len(), 2);
        assert_eq!(reloaded.active_tab_index, Some(1));
        assert_eq!(reloaded.layout.active_left_tool.as_deref(), Some("commit"));

        let payload = runtime
            .block_on(load_session_for_project(paths.clone(), meta.root.clone()))
            .expect("load session");
        assert_eq!(payload.warning, None);
        assert!(payload.apply_expanded_dirs);
        assert_eq!(payload.loaded_tabs.len(), 2);
        assert_eq!(
            payload.loaded_tabs[0].tab.rel_path,
            PathBuf::from("src/Main.java")
        );
        assert!(payload.loaded_tabs[0].buffer.is_some());
        assert!(payload.loaded_tabs[1].buffer.is_some());

        // Delete one tab file on disk -> degrades cleanly to the remaining tab.
        std::fs::remove_file(project.path().join("src/Helper.java")).expect("delete Helper.java");
        let partial = runtime
            .block_on(load_session_for_project(paths.clone(), meta.root.clone()))
            .expect("load partial session");
        assert_eq!(partial.warning, None);
        assert_eq!(partial.loaded_tabs.len(), 1);
        assert_eq!(
            partial.loaded_tabs[0].tab.rel_path,
            PathBuf::from("src/Main.java")
        );

        // Corrupt session.json -> degrades cleanly with warning and empty tabs.
        std::fs::write(&saved_path, "{ broken json").expect("corrupt session");
        let fallback = runtime
            .block_on(load_session_for_project(paths, meta.root))
            .expect("load corrupted fallback");
        assert!(fallback.warning.is_some());
        assert!(!fallback.apply_expanded_dirs);
        assert_eq!(fallback.loaded_tabs.len(), 0);
    }

    #[test]
    fn session_write_handle_flushes_cleanly() {
        let runtime = build_io_runtime().expect("runtime");
        let writer = SessionWriteHandle::start(runtime.handle(), None);
        let ack = writer.flush_async(runtime.handle());
        runtime
            .block_on(async move { tokio::time::timeout(Duration::from_secs(2), ack).await })
            .expect("flush async completes")
            .expect("ack received");
        writer.flush_blocking(runtime.handle());
    }
}
