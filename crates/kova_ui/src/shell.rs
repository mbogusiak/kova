//! `IntelliJ` New UI *Islands* workspace shell (`WorkspaceShell`) and startup telemetry (`StartupMetrics`).
//!
//! The shell composes the headless dock models from [`crate::dock`] into the Phase 1 layout:
//! integrated 36 px title bar, left/right tool window stripes, the *Project* and *Structure*
//! docks, the multi-tab editor area with a recursive [`SplitTree`], the bottom panel
//! (*Problems* / *Run* / *Terminal*) and the 28 px status bar with the Vim mode pill.
//!
//! No filesystem scanning or parsing ever runs inside `render()`: the project tree is scanned
//! on the background executor after the first frame, files are read off-thread, and the
//! *Structure* outline / syntax problems are extracted by `kova_syntax` on the background
//! executor whenever the active document changes.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext as _, Bounds, ClickEvent, Context, Div, Entity, FocusHandle, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Render, ScrollHandle,
    ScrollStrategy, SharedString, Stateful, StatefulInteractiveElement as _, Styled, Subscription,
    Task, UniformListScrollHandle, Window, div, px, relative, uniform_list,
};
use kova_buffer::{Buffer, BufferSnapshot};
use kova_core::builtin_actions::builtin_action_registry_ref;
use kova_core::completion::CompletionTriggerKind;
use kova_core::hover::HoverDocTrigger;
use kova_core::jetbrains_keymap_layer_ref;
use kova_core::markdown::{MarkdownViewMode, is_markdown_path};
use kova_core::navigation::{
    NavLocation, NavigationHistory, SourceLanguageKind, extract_symbol_query,
    resolve_local_definition,
};
use kova_core::perf::{
    BudgetKind, budgets, check_duration_budget, check_rss_budget, current_process_rss_bytes,
};
use kova_core::project::{ActiveProject, BuildSystemKind, ProjectScanOptions, scan_project};
use kova_core::sql_console::{
    ConsoleDropdownKind, QueryConsoleId, QueryConsoleState, QueryHistoryStore, QueryOutcome,
    SqlDialect, SqlExecutionTarget, resolve_execution_target, statement_at_cursor,
};
use kova_syntax::{
    Highlighter, LanguageRegistry, SyntaxEngine, SyntaxEngineConfig, detect_language,
};
use kova_theme::{RgbaColor, StatusState, SyntaxLanguage};

mod agent_handoff;
mod blocked_queue;
mod build_tools;
mod completion;
mod context_menu;
mod database;
mod db_studio;
mod debug;
mod diagnostics;
mod finish_menu;
mod git;
mod git_views;
mod hover_doc;
mod image_viewer;
mod mini_herdr;
mod open_project_modal;
mod parameter_info;
mod project;
mod project_dropdown;
mod project_panel;
mod project_sidebar;
mod quick_fix;
mod refactor;
mod update_modal;
mod worktree_bar;
mod worktree_tabs;

use context_menu::ContextMenuState;
use worktree_tabs::WorktreeLiveSnapshot;

pub use agent_handoff::is_run_debug_handoff_eligible;
pub use blocked_queue::{
    BlockedQueueItem, BlockedQueueKeyOutcome, BlockedQueueModel, BlockedQueueSnapshot,
};
pub use build_tools::{
    BUILD_TOOLS_ACTION_TITLE, BUILD_TOOLS_TAB_KEY, BUILD_TOOLS_TAB_TITLE, BuildRowKind,
    BuildToolRow, BuildToolsEntryPoint, BuildToolsState, open_build_tools_in_center_tabs,
    render_build_tool_stripe_icon,
};
pub use finish_menu::{
    FinishActionKind, FinishActionState, FinishConfirmation, FinishMenuModel, FinishOutcome,
};
pub use open_project_modal::{
    AddProjectField, AddProjectKeyOutcome, AddProjectModal, AddProjectPreview,
    AddProjectSourceMode, AddProjectSubmit, MAX_DIRTY_PREVIEW_ITEMS, OpenProjectButton,
    OpenProjectDirtyEntry, OpenProjectKeyOutcome, OpenProjectModal, OpenProjectModalMode,
    ProjectHostCommand, ProjectHostSink, inspect_project_preview, render_add_project_modal,
    stack_display_label,
};
pub use project::{
    OpenProjectRequestOutcome, PendingProjectSwitch, RestoredSessionTab, SwitchProjectError,
    SwitchProjectMode, canonicalize_or_raw, paths_match,
};
use project_dropdown::ProjectDropdownState;
pub use project_dropdown::{
    NO_RECENT_PROJECTS_PLACEHOLDER, PROJECT_DROPDOWN_WIDTH_PX, ProjectDropdownAction,
    ProjectDropdownKeyOutcome, ProjectDropdownModel, ProjectDropdownRow, RECENT_PROJECTS_HEADER,
    abbreviate_home, dropdown_origin,
};
use project_panel::NewProjectItemModal;
pub use project_panel::{
    NewEntryKind, NewItemKeyOutcome, NewProjectItemState, create_project_item_on_disk,
};
pub use update_modal::{
    UpdateBannerAction, UpdateFailureKind, UpdateHostCommand, UpdateHostSink, UpdateKeyOutcome,
    UpdateModalButton, UpdateModalModel, UpdateUiState, format_bytes,
};
pub use worktree_bar::{
    FinishOperationResult, MAX_WORKTREE_PORT_OFFSET, NewTaskField, NewTaskKeyOutcome,
    NewTaskWorktreeModal, WorktreeAccentSlot, WorktreeAgentStatus, WorktreeBarItem,
    WorktreeBarLayoutMetrics, WorktreeBarSnapshot, WorktreeHostCommand, WorktreeHostSink,
    WorktreeItemMenuAction, WorktreeTopBarModel, resolve_new_task_project_id,
};

use crate::controls::ControlPalette;
use crate::database::add_source_modal::AddDataSourceModal;
use crate::database::console::{
    ConsoleHeaderAction, HistoryKeyOutcome, HistoryModalAction, QueryHistoryOverlay,
    console_tab_title, console_virtual_path, render_console_dropdown_overlay,
    render_console_header, render_env_badge, render_query_history_modal,
};
use crate::database::explorer::DatabaseExplorerModel;
use crate::database::{
    ConnectionStatus, DEFAULT_PREVIEW_ROW_LIMIT, DataSourceConfig, DataSourceId, DataSourceSecrets,
    DataSourceSummary, DatabaseCommand, DatabaseCommandSink, DatabaseEvent, DatabaseResultsModel,
    DbResultAgentPayload, DbResultAgentSink, DdlAgentPayload, DdlAgentSink, SecretRef,
    SqlErrorInfo, build_db_result_agent_payload,
};
use crate::debugger::{DebugCommand, DebugCommandSink, DebugStateHandoffSink, DebuggerModel};
use crate::dock::bottom_panel::BOTTOM_TAB_BAR_HEIGHT_PX;
use crate::dock::focus::STATUSBAR_HEIGHT_PX;
use crate::dock::project_tree::{
    PROJECT_INDENT_PX, file_icon_kind_for, is_read_only_tree_path, lang_hint_for,
};
use crate::dock::structure::{STRUCTURE_ROW_HEIGHT_PX, kind_icon};
use crate::dock::{
    BadgeVariant, BottomPanelModel, BottomTab, BuildLogKind, BuildRunStatus, Direction,
    DockLayoutState, DockToolId, FileIconKind, FocusModeVariant, FocusTilingController,
    FocusToggle, FocusedRegion, LayoutDensity, LeftPanelMode, LspStatusState,
    PROJECT_RAIL_WIDTH_PX, PaneId, PinnedChangedFilesModel, PortBadgeViewModel, ProblemEntry,
    ProblemRow, ProblemSeverity, ProjectIconPalette, ProjectNode, ProjectNodeKind,
    ProjectRailModel, ProjectRailTooltip, ProjectTreeModel, PullMainState, SplitAxis, SplitTree,
    StatusBarContextSnapshot, StatusBarPortState, StatusBarState, StructureModel,
    TabBarRunWidgetModel, TabGroupModel, TabId, TabItem, ToolStripeTooltip, TreeActivation,
    VimModeBadge, format_breadcrumb_label, render_add_project_icon, render_file_icon,
    render_project_tile_with_blocked, render_tool_icon, stripe_icon_color,
};
use crate::document::{
    CompletionSink, DefinitionOutcome, DefinitionRequest, DefinitionSink, DefinitionTargetKind,
    DocumentState, HoverDocSink, ParameterInfoSink, QuickFixExecuteSink, QuickFixSink,
    SAVE_PATH_REQUIRED_MESSAGE, SaveAction, SaveSink, SaveTicket, StatusKind, WorktreeDocumentKey,
};
use crate::editor::actions::{Save, WORKSPACE_KEY_CONTEXT};
use crate::editor::completion::CompletionPopupState;
use crate::editor::hover_doc::HoverPopupState;
use crate::editor::parameter_info::ParameterInfoState;
use crate::editor::quick_fix::QuickFixPopupState;
use crate::editor::refactor::RefactorPopupState;
use crate::editor::syntax::{EditorSyntax, RunEntryPointRequested};
use crate::editor::vim::VimKeyResult;
use crate::editor::{
    EditorEvent, EditorView, SharedBuffer, is_go_to_def_modifiers, supports_jsx_tags,
};
use crate::git::{
    BranchesPopup, CommitPanel, DiffViewerView, GitLogPanel, MergeResolverView, is_git_view_key,
};
use crate::http_runner::HttpResponseView;
use crate::keymap::{
    CHORD_TIMEOUT, DispatchContext, DispatchOutcome, ExCommand, ExCommandLine, ExLineEvent,
    KeyDispatchLayer, KeyRoute, RouteFlags, ShellAction, is_text_composition, key_route,
    parse_ex_command, shortcut_stroke, vim_stroke,
};
use crate::markdown_preview::{MarkdownPreviewEvent, MarkdownPreviewView};
use crate::search::find_in_files::render_find_in_files_row;
use crate::search::modal::render_search_row;
use crate::search::{
    FindInFilesKeyOutcome, FindInFilesModal, FindInFilesState, SearchEntry, SearchEntryKind,
    SearchEverywhereModal, SearchEverywhereState, SearchKeyOutcome, SearchScope, SearchTarget,
    append_structure_search_entries, index_js_ts_project_symbols, search_text_in_buffers_and_paths,
};
use crate::settings::view::{SettingsClick, SettingsKey};
use crate::settings::{
    DebugSink, ReloadOutcome, SettingsKeyOutcome, SettingsSource, SettingsView,
    SettingsWriteRequest, SettingsWriteSink,
};
use crate::terminal::terminal_dock::TerminalDockEvent;
use crate::terminal::{
    TerminalDock, TerminalLaunch, TerminalPanelMode, TerminalPanelState, TerminalShortcut,
    TerminalView, is_toggle_terminal_backtick_shortcut, is_toggle_terminal_maximize_shortcut,
    terminal_shortcut,
};
use crate::test_runner::test_runner_panel::{self, TestRunnerHandler};
use crate::test_runner::{
    TestRunRequest, TestRunSink, TestRunnerAction, TestRunnerColors, TestRunnerModel,
};
use crate::theme::{KovaTheme, hsla_from_rgba};
use git_views::CommitDockTab;
use kova_config::{
    KovaSettings, ProjectBuildTool, ProjectConfig, ProjectConfigDocument, RunConfigKind,
    RunConfiguration, SettingsDocument,
};
use kova_syntax::EntryPointKind;
use kova_tools::git::GitRepository;
use kova_tools::http_runner::{
    HttpEnvironments, HttpExecutor, HttpExecutorConfig, HttpFile, HttpRequestSpec,
    discover_project_root, prepare_request_at_line,
};
use kova_tools::junit::{BuildTool, OutputStream, RunEvent, TestEvent, TestRun, detect_run_label};

/// Canonical Islands UI layout geometry (`KOVA-025` spec §FR-1, `new_ui_dock_mockup.svg`).
/// Outer margin, island gap and focus ring width come from [`LayoutDensity`] (`KOVA-026`);
/// the title bar, status bar and stripe sizes are shared with [`crate::dock::focus`].
const ISLAND_RADIUS_PX: f32 = 10.0;
const TAB_BAR_HEIGHT_PX: f32 = 34.0;
const STATUSBAR_RADIUS_PX: f32 = 8.0;
const STRIPE_INDICATOR_WIDTH_PX: f32 = 2.5;
/// Split ratio step of one `ResizeSplit` shortcut.
const RESIZE_SPLIT_STEP: f32 = 0.05;
pub(crate) const DOCK_HEADER_HEIGHT_PX: f32 = 32.0;
const FILTER_BAR_HEIGHT_PX: f32 = 26.0;
/// Debounce applied before re-running `kova_syntax` analysis after an edit. Editors keep
/// painting the previous syntax snapshot (stale fallback) until the new one arrives.
const ANALYSIS_DEBOUNCE: Duration = Duration::from_millis(60);
/// Upper bound on syntax problems collected per document.
const MAX_SYNTAX_PROBLEMS: usize = 200;

#[cfg(target_os = "macos")]
const TITLEBAR_LEFT_PADDING_PX: f32 = 78.0;
#[cfg(not(target_os = "macos"))]
const TITLEBAR_LEFT_PADDING_PX: f32 = 14.0;

/// Project-relative path of the built-in welcome document shown before a project is opened.
const WELCOME_DOCUMENT_PATH: &str = "src/main/java/dev/kova/demo/KovaApplication.java";

/// Diagnostic snapshot of cold-start latency and process memory measured after the first frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupMetrics {
    /// Elapsed time from process entry (`main`) until the first painted frame completed.
    pub cold_start_duration: Option<Duration>,
    /// Whether `cold_start_duration` satisfies `< COLD_START_MAX` (`120 ms`).
    pub cold_start_within_budget: Option<bool>,
    /// Resident Set Size (RSS) of the process sampled after the first frame, in bytes.
    pub rss_bytes: Option<u64>,
    /// Whether `rss_bytes` satisfies `< MAX_PROCESS_RSS_BYTES` (`150 MiB`).
    pub rss_within_budget: Option<bool>,
    /// Active GPU presentation backend name (`"Metal"` on macOS, `"Vulkan"` on Linux).
    pub backend_name: &'static str,
}

impl Default for StartupMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl StartupMetrics {
    /// Creates an unmeasured [`StartupMetrics`] record for the active platform GPU backend.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cold_start_duration: None,
            cold_start_within_budget: None,
            rss_bytes: None,
            rss_within_budget: None,
            backend_name: Self::active_backend_name(),
        }
    }

    /// Returns the expected GPU backend label for the compiled target OS.
    #[must_use]
    pub const fn active_backend_name() -> &'static str {
        if cfg!(target_os = "macos") {
            "Metal"
        } else if cfg!(target_os = "linux") {
            "Vulkan"
        } else {
            "GPU"
        }
    }

    /// Records first-frame elapsed duration and optional RSS reading against Kova budgets.
    pub fn record_first_frame(&mut self, elapsed: Duration, rss_bytes: Option<u64>) {
        let cold_report =
            check_duration_budget(BudgetKind::ColdStart, elapsed, budgets::COLD_START_MAX);
        self.cold_start_duration = Some(elapsed);
        self.cold_start_within_budget = Some(cold_report.is_within_budget());

        self.rss_bytes = rss_bytes;
        self.rss_within_budget = rss_bytes.map(|bytes| check_rss_budget(bytes).is_within_budget());
    }

    /// Returns `true` when both cold-start latency and RSS memory were measured within budget.
    #[must_use]
    pub const fn is_within_budgets(&self) -> bool {
        matches!(
            (self.cold_start_within_budget, self.rss_within_budget),
            (Some(true), Some(true))
        )
    }

    /// Formats the cold-start duration label for the status bar (e.g., `"Start: 48 ms"`).
    #[must_use]
    pub fn format_start_label(&self) -> String {
        match self.cold_start_duration {
            Some(duration) => format!("Start: {} ms", duration.as_millis()),
            None => "Start: -- ms".to_owned(),
        }
    }

    /// Formats the process RSS footprint in MiB for the status bar (e.g., `"42.1 MiB"`).
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "process RSS in bytes fits accurately in f64 for MiB status reporting"
    )]
    pub fn format_rss_label(&self) -> String {
        match self.rss_bytes {
            Some(bytes) => {
                let mib = bytes as f64 / (1024.0 * 1024.0);
                format!("{mib:.1} MiB")
            }
            None => "-- MiB".to_owned(),
        }
    }

    /// Formats a compact summary combining start time, RSS footprint, and GPU backend.
    #[must_use]
    pub fn format_summary(&self) -> String {
        format!(
            "{} | {} | {}",
            self.format_start_label(),
            self.format_rss_label(),
            self.backend_name
        )
    }

    /// Formats a structured single-line probe report for automated cold-start benchmarks.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "sub-second cold-start microseconds convert cleanly to f64 milliseconds"
    )]
    pub fn format_probe_line(&self) -> String {
        let cold_start_ms = self.cold_start_duration.map_or_else(
            || "na".to_owned(),
            |d| format!("{:.2}", d.as_secs_f64() * 1000.0),
        );
        let rss_bytes = self
            .rss_bytes
            .map_or_else(|| "na".to_owned(), |bytes| bytes.to_string());
        format!(
            "cold_start_ms={cold_start_ms} rss_bytes={rss_bytes} backend={} within_budget={}",
            self.backend_name,
            self.is_within_budgets()
        )
    }
}

type FirstFrameCallback = Box<dyn FnOnce(&StartupMetrics)>;

/// A request to compile/build the active project (`Build Project`, `Cmd+F9`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildRunRequest {
    /// Worktree owning this build (`KOVA-104`).
    pub worktree_id: Option<kova_core::WorktreeId>,
    /// Identifier echoed by the host with every [`BuildEvent`] batch.
    pub run_id: u64,
    /// Human-readable label shown in the *Run* panel header.
    pub label: String,
    /// Bound project root (`None` when no workspace is open).
    pub project_root: Option<PathBuf>,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
    /// Explicit Maven/Gradle command; `None` uses the project's BSP build (`KOVA-087`).
    pub command: Option<kova_core::BuildToolCommand>,
    /// Dirty path-backed project files flushed atomically before spawning the build.
    pub pending_saves: Vec<(PathBuf, String)>,
}

/// Streaming event emitted by the host build runner back to [`WorkspaceShell`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildEvent {
    /// Build started on the host.
    Started {
        /// Human-readable label.
        label: String,
    },
    /// Streamed output line from the compiler or build tool.
    Output {
        /// Output stream (`Stdout` or `Stderr`).
        stream: OutputStream,
        /// Line text.
        text: String,
        /// Optional clickable source location `(file, 1_based_line, 1_based_col)`.
        target: Option<(String, usize, usize)>,
    },
    /// Build finished.
    Finished {
        /// Whether the build exited with status `0`.
        success: bool,
        /// Elapsed wall-clock duration in milliseconds.
        duration_ms: u64,
        /// Optional error or summary message.
        message: Option<String>,
    },
}

/// Host callback executing a [`BuildRunRequest`] off the UI thread.
pub type BuildRunSink = Arc<dyn Fn(BuildRunRequest) + Send + Sync>;

/// A request to start the project with its default run (`▶`, `KOVA-083`): Spring Boot,
/// Quarkus, Gradle `application`, a `main` class or `cargo run`, detected by the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRunRequest {
    /// Worktree owning this project run (`KOVA-104`).
    pub worktree_id: Option<kova_core::WorktreeId>,
    /// Identifier echoed by the host with every [`RunEvent`] batch.
    pub run_id: u64,
    /// Project root.
    pub project_root: PathBuf,
    /// Explicit port offset configuration for this worktree run (`KOVA-105`).
    pub port_config: Option<kova_core::PortOffsetConfig>,
    /// Optional `package.json` script name to execute instead of auto-detecting (`KOVA-128`).
    pub script: Option<String>,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
    /// Dirty path-backed project files flushed atomically before spawning the run.
    pub pending_saves: Vec<(PathBuf, String)>,
}

/// Host callback executing a [`ProjectRunRequest`] off the UI thread.
pub type ProjectRunSink = Arc<dyn Fn(ProjectRunRequest) + Send + Sync>;

/// State of the default project run shown in the *Run* panel (`KOVA-083`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProjectRunStatus {
    Running { label: String },
    Finished { exit_code: Option<i32> },
}

/// Which active background runner task to cancel on `Stop` (`Cmd+F2` / `■`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CancelRunKind {
    /// Cancel only the active `Build Project` process.
    Build,
    /// Cancel only the active test runner process.
    Test,
    /// Stop the default project run (`▶`): `SIGTERM` to its process group, then `SIGKILL`.
    Run,
    /// Send Flutter's hot-reload key to the active Flutter run.
    HotReload,
    /// Cancel every active build, test and project run.
    All,
}

/// Worktree-scoped cancellation request handed to [`CancelRunSink`] (`KOVA-104`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRunRequest {
    /// Worktree whose process(es) should be cancelled (`None` for single-project mode).
    pub worktree_id: Option<kova_core::WorktreeId>,
    /// Which process kind to cancel.
    pub kind: CancelRunKind,
}

impl CancelRunRequest {
    /// Creates a worktree-scoped cancellation request.
    #[must_use]
    pub const fn new(worktree_id: Option<kova_core::WorktreeId>, kind: CancelRunKind) -> Self {
        Self { worktree_id, kind }
    }
}

/// Host callback cancelling an in-flight build, test or project run.
pub type CancelRunSink = Arc<dyn Fn(CancelRunRequest) + Send + Sync>;

/// Resolved Hsla colours for one frame (copied into row closures without borrowing the theme).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Palette {
    pub(crate) island: Hsla,
    pub(crate) hover: Hsla,
    pub(crate) active: Hsla,
    pub(crate) tab_active: Hsla,
    pub(crate) input: Hsla,
    pub(crate) border_island: Hsla,
    pub(crate) border_subtle: Hsla,
    pub(crate) border_focus: Hsla,
    pub(crate) tab_indicator: Hsla,
    pub(crate) text_primary: Hsla,
    pub(crate) text_secondary: Hsla,
    pub(crate) text_muted: Hsla,
    pub(crate) run_icon: Hsla,
    pub(crate) warning: Hsla,
    pub(crate) error: Hsla,
    border_strong_rgba: RgbaColor,
}

impl Palette {
    pub(crate) fn border_strong(self) -> Hsla {
        hsla_from_rgba(self.border_strong_rgba)
    }

    pub(crate) fn from_theme(theme: &KovaTheme) -> Self {
        Self {
            island: hsla_from_rgba(theme.surfaces().island),
            hover: hsla_from_rgba(theme.surfaces().hover),
            active: hsla_from_rgba(theme.surfaces().active),
            tab_active: hsla_from_rgba(theme.surfaces().tab_active),
            input: hsla_from_rgba(theme.surfaces().input),
            border_island: hsla_from_rgba(theme.borders().island),
            border_subtle: hsla_from_rgba(theme.borders().subtle),
            border_focus: hsla_from_rgba(theme.borders().focus),
            tab_indicator: hsla_from_rgba(theme.borders().tab_indicator),
            text_primary: hsla_from_rgba(theme.text().primary),
            text_secondary: hsla_from_rgba(theme.text().secondary),
            text_muted: hsla_from_rgba(theme.text().muted),
            run_icon: hsla_from_rgba(theme.gutter().run_icon),
            warning: hsla_from_rgba(theme.editor().diagnostic_warning),
            error: hsla_from_rgba(theme.editor().diagnostic_error),
            border_strong_rgba: theme.borders().strong,
        }
    }
}

fn rgb_hex(hex: u32) -> Hsla {
    let [_, r, g, b] = hex.to_be_bytes();
    gpui::Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: 1.0,
    }
    .into()
}

fn render_small_close_icon(color: Hsla) -> AnyElement {
    crate::dock::project_icons::vector_icon(10.0, 10.0, move |ox, oy, window| {
        crate::dock::project_icons::stroke_segments(
            window,
            1.3,
            color,
            &[&[(2.2, 2.2), (7.8, 7.8)], &[(7.8, 2.2), (2.2, 7.8)]],
            ox,
            oy,
        );
    })
}

fn render_status_branch_icon(color: Hsla) -> AnyElement {
    crate::dock::project_icons::vector_icon(11.0, 11.0, move |ox, oy, window| {
        crate::dock::project_icons::stroke_segments(
            window,
            1.2,
            color,
            &[
                &[(3.0, 2.2), (3.0, 8.8)],
                &[(8.0, 3.2), (8.0, 5.4), (3.0, 7.2)],
            ],
            ox,
            oy,
        );
    })
}

struct MarkdownPreviewEntry {
    preview: Entity<MarkdownPreviewView>,
    _subscription: Subscription,
}

/// One editor split pane: its tab group plus one [`EditorView`] per open tab.
struct PaneState {
    tabs: TabGroupModel,
    editors: HashMap<TabId, Entity<EditorView>>,
    subscriptions: HashMap<TabId, Subscription>,
    markdown_modes: HashMap<TabId, MarkdownViewMode>,
    markdown_previews: HashMap<TabId, MarkdownPreviewEntry>,
    /// Git Diff Viewer tabs (`KOVA-080`).
    diff_views: HashMap<TabId, (Entity<DiffViewerView>, Subscription)>,
    /// 3-way Merge Resolver tabs (`KOVA-080`).
    merge_views: HashMap<TabId, (Entity<MergeResolverView>, Subscription)>,
    /// Maven / Gradle `BuildTools` tabs hosted in this center pane (`KOVA-096`).
    build_tools_tabs: HashSet<TabId>,
    /// Database table / query result tabs hosted directly in this center pane.
    db_result_tabs: HashMap<TabId, u64>,
    /// Native GPU image preview tabs hosted directly in this center pane.
    image_views: HashMap<TabId, image_viewer::ImageTabState>,
}

impl PaneState {
    fn new(id: PaneId) -> Self {
        Self {
            tabs: TabGroupModel::new(id),
            editors: HashMap::new(),
            subscriptions: HashMap::new(),
            markdown_modes: HashMap::new(),
            markdown_previews: HashMap::new(),
            diff_views: HashMap::new(),
            merge_views: HashMap::new(),
            build_tools_tabs: HashSet::new(),
            db_result_tabs: HashMap::new(),
            image_views: HashMap::new(),
        }
    }

    fn active_editor(&self) -> Option<&Entity<EditorView>> {
        self.tabs
            .active_tab_id()
            .and_then(|tab| self.editors.get(&tab))
    }

    fn active_markdown_mode(&self) -> Option<MarkdownViewMode> {
        self.tabs
            .active_tab_id()
            .and_then(|tab| self.markdown_modes.get(&tab))
            .copied()
    }

    fn active_markdown_preview(&self) -> Option<&Entity<MarkdownPreviewView>> {
        self.tabs
            .active_tab_id()
            .and_then(|tab| self.markdown_previews.get(&tab))
            .map(|entry| &entry.preview)
    }

    fn set_markdown_mode(&mut self, tab: TabId, mode: MarkdownViewMode) -> bool {
        if let Some(slot) = self.markdown_modes.get_mut(&tab) {
            *slot = mode;
            true
        } else {
            false
        }
    }

    fn remove_tab_state(&mut self, tab: TabId) {
        self.tabs.close_tab(tab);
        self.editors.remove(&tab);
        self.subscriptions.remove(&tab);
        self.markdown_modes.remove(&tab);
        self.markdown_previews.remove(&tab);
        self.diff_views.remove(&tab);
        self.merge_views.remove(&tab);
        self.build_tools_tabs.remove(&tab);
        self.db_result_tabs.remove(&tab);
        self.image_views.remove(&tab);
    }
}

/// Resizable island targeted by an in-progress splitter drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    ProjectSidebar,
    LeftDock,
    RightDock,
    BottomPanel,
    DbColumn { col_idx: usize },
}

#[derive(Debug, Clone, Copy)]
struct DragState {
    target: DragTarget,
    start_mouse: f32,
    start_value: f32,
}

/// Output of one background `kova_syntax` analysis pass.
struct AnalysisResult {
    engine: Option<Arc<SyntaxEngine>>,
    structure: StructureModel,
    problems: Vec<ProblemEntry>,
    /// Syntax errors as byte-range editor diagnostics (`KOVA-076`).
    syntax_diagnostics: Vec<kova_core::diagnostics::EditorDiagnostic>,
    /// Highlight / fold / entry-point snapshot pushed to every editor showing the document.
    syntax: Option<Arc<EditorSyntax>>,
}

/// Explicitly selected target of `▶` / `run.run_last` (`Ctrl+R` / `Shift+F10`).
///
/// Only a `kova.toml` run configuration is sticky; gutter runs, `.http` requests and
/// `Tests ✓` never change what `▶` starts (`KOVA-083`), so without one `▶` always starts the
/// project's default run.
#[derive(Debug, Clone, Copy)]
enum LastRunTarget {
    RunConfig(usize),
}

/// What `▶` starts: `Some(index)` of the selected run configuration, `None` for the project's
/// default run. Test runs, gutter runs and the open editor never influence it (`KOVA-083`).
fn play_target(last_run: Option<LastRunTarget>, run_config_count: usize) -> Option<usize> {
    match last_run {
        Some(LastRunTarget::RunConfig(idx)) if idx < run_config_count => Some(idx),
        _ => None,
    }
}

/// Last test run started from the gutter, a run configuration or `Tests ✓` (kept apart from
/// [`LastRunTarget`] so `▶` never repeats tests).
#[derive(Debug, Clone)]
pub(super) struct LastTestRun {
    label: String,
}

/// Root GPUI view rendering the *Kova Islands* `IntelliJ` New UI workspace.
/// Cached per-project UI state restored immediately when switching projects in the left
/// `Project Rail` (`KOVA-137`), followed by a silent background refresh.
/// One diagnostic entry exposed over local IPC (`KOVA-144`, `KOVA-147`).
#[derive(Debug, Clone)]
pub struct IpcDiagnosticItem {
    /// File path or name.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub col: usize,
    /// Severity string (`"error"`, `"warning"`, `"info"`).
    pub severity: &'static str,
    /// Diagnostic message.
    pub message: String,
}

/// One workspace symbol / reference / definition match exposed over local IPC / MCP (`KOVA-145`).
#[derive(Debug, Clone)]
pub struct IpcSymbolMatch {
    /// Matched symbol name.
    pub name: String,
    /// Kind label (`"class"`, `"fn"`, `"interface"`, `"reference"`, etc.).
    pub kind: String,
    /// Project-relative file path.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub col: usize,
    /// Trimmed source line preview.
    pub preview: String,
}

/// One debugger stack frame exposed over local IPC / MCP (`KOVA-149`).
#[derive(Debug, Clone)]
pub struct IpcDebugFrame {
    /// Method or frame display name.
    pub name: String,
    /// Optional source file path.
    pub file: Option<PathBuf>,
    /// 1-based line number.
    pub line: u32,
}

/// One debugger local variable exposed over local IPC / MCP (`KOVA-149`).
#[derive(Debug, Clone)]
pub struct IpcDebugVariable {
    /// Variable name.
    pub name: String,
    /// Formatted value string.
    pub value: String,
    /// Optional type label.
    pub type_name: Option<String>,
}

/// Live DAP debugger state snapshot exposed over local IPC / MCP (`KOVA-149`).
#[derive(Debug, Clone)]
pub struct IpcDebugState {
    /// Human-readable status (`Idle`, `Running`, `Suspended (...)`, `Terminated`).
    pub status: String,
    /// Stack frames of the suspended thread.
    pub frames: Vec<IpcDebugFrame>,
    /// Visible local variables for the selected frame.
    pub variables: Vec<IpcDebugVariable>,
}

/// One pending Batch Review comment exposed over local IPC / MCP (`KOVA-149`).
#[derive(Debug, Clone)]
pub struct IpcReviewComment {
    /// Repository-relative file path.
    pub path: String,
    /// Location label (e.g. `L42-L45`).
    pub location: String,
    /// Reviewer comment text.
    pub body: String,
    /// Secret-redacted diff excerpt.
    pub excerpt: String,
    /// Whether the comment anchor is stale after subsequent edits.
    pub stale: bool,
}

/// One run configuration entry exposed over local IPC / MCP (`KOVA-146`).
#[derive(Debug, Clone)]
pub struct IpcRunConfigItem {
    /// Display name (e.g. `"backend · bootRun"` or `"storefront · pnpm dev"`).
    pub name: String,
    /// Configuration kind label (e.g. `"Gradle"`, `"Node"`, `"Flutter"`).
    pub kind: &'static str,
    /// Optional module working directory relative to project root.
    pub working_dir: Option<String>,
    /// Optional task/script/goal string.
    pub task: Option<String>,
}

/// One database datasource summary exposed over local IPC / MCP (`KOVA-146`).
#[derive(Debug, Clone)]
pub struct IpcDataSourceItem {
    /// Stable datasource identifier.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Engine label (e.g. `"PostgreSQL"`, `"MySQL"`, `"SQLite"`).
    pub engine: String,
    /// Environment tag (e.g. `"LOCAL"`, `"STAGING"`, `"PROD"`).
    pub environment: String,
    /// Whether the datasource is marked read-only.
    pub read_only: bool,
    /// Whether a live connection is currently established.
    pub connected: bool,
    /// Loaded schema names.
    pub schemas: Vec<String>,
}

/// One worktree entry exposed over local IPC (`KOVA-147`).
#[derive(Debug, Clone)]
pub struct IpcWorktreeItem {
    /// Checked-out branch label.
    pub branch: String,
    /// Whether this is the primary `main BASE` worktree.
    pub is_main_base: bool,
    /// Number of modified files in this worktree.
    pub changed_count: usize,
    /// Whether this worktree is currently active.
    pub is_active: bool,
}

/// Live workspace snapshot exposed to the local IPC server (`KOVA-142`, `KOVA-143`).
#[derive(Debug, Clone)]
pub struct IpcWorkspaceState {
    /// Active project display name, if any.
    pub active_project: Option<String>,
    /// Active project/worktree root directory, if any.
    pub active_project_root: Option<PathBuf>,
    /// Active Git branch / worktree label, if any.
    pub active_worktree_branch: Option<String>,
    /// Active editor file path, if any.
    pub active_file: Option<PathBuf>,
    /// Open tab paths in the active pane.
    pub open_tabs: Vec<PathBuf>,
    /// Names of all projects in the Project Rail.
    pub open_projects: Vec<String>,
    /// Discovered monorepo module names in the active project.
    pub modules: Vec<String>,
    /// Whether any Run / Build / Test process is active.
    pub is_running: bool,
    /// Total number of attention alerts across projects/terminals.
    pub blocked_count: usize,
}

/// Context menu opened by right-clicking a project tile in the left `Project Rail`.
#[derive(Clone)]
struct ProjectRailContextMenu {
    root: PathBuf,
    is_active: bool,
    position: gpui::Point<Pixels>,
}

#[derive(Clone)]
struct ProjectSwitchCache {
    project_tree: ProjectTreeModel,
    build_tools: BuildToolsState,
    git_repo: Option<Arc<GitRepository>>,
    workspace_git_repos: Vec<crate::git::WorkspaceGitRepo>,
    git_branch: String,
    workspace_modules: Vec<kova_core::WorkspaceModule>,
    run_configs: Vec<RunConfiguration>,
    db_results: DatabaseResultsModel,
    /// Open DB table tabs in the active editor: `(path, title, query_id, was_active)`.
    db_editor_tabs: Vec<(PathBuf, String, u64, bool)>,
    db_export_menu_open: bool,
    /// Active connection entered inside Database Studio (`None` = full-screen Connections Launcher).
    db_studio_active_source: Option<DataSourceId>,
    /// Active tab selected inside dedicated Database Studio mode (`⌘6`).
    db_studio_active_tab: Option<db_studio::DbStudioTab>,
    /// Last non-database Code tab active before entering Database Studio, restored on `⌘1`.
    last_code_tab_id: Option<TabId>,
}

/// Root GPUI view implementing the `IntelliJ` New UI Islands shell.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent startup, loading and Vim flags of the root view"
)]
pub struct WorkspaceShell {
    process_start: Instant,
    metrics: StartupMetrics,
    first_frame_scheduled: bool,
    exit_after_first_frame: bool,
    on_first_frame: Option<FirstFrameCallback>,
    /// Active project: root, titlebar name and generation-tagged loading phase (`KOVA-049`).
    project: ActiveProject,
    /// Active `(ProjectId, WorktreeId)` context key (`KOVA-099`).
    active_worktree: Option<kova_core::WorktreeContextKey>,
    /// Canonical project root (stable across linked worktree switches).
    active_project_root: Option<PathBuf>,
    /// Live editor snapshots preserved for inactive worktrees (`KOVA-099`).
    worktree_snapshots: HashMap<kova_core::WorktreeContextKey, WorktreeLiveSnapshot>,
    /// Per-document `Code` vs `Diff` toggle state in the active worktree (`KOVA-099`).
    document_modes: HashMap<PathBuf, kova_core::EditorDocumentMode>,
    /// Pinned Run/Debug widget anchored at the right edge of the editor tab bar (`KOVA-099`).
    tab_bar_run_widget: TabBarRunWidgetModel,
    /// Whether initial workspace session restoration completed for the active project (`KOVA-078`).
    session_ready: bool,
    /// Canonical workspace hash supplied by [`Self::apply_restored_session`] (`KOVA-078`).
    session_workspace_hash: Option<String>,
    /// Expanded directory paths deferred until `load_project` finishes scanning (`KOVA-078`).
    pending_expanded_dirs: Option<BTreeSet<PathBuf>>,
    pub(crate) dock_layout: DockLayoutState,
    project_tree: ProjectTreeModel,
    /// Discovered monorepo / full-stack modules in the active worktree (`KOVA-138`, `KOVA-141`).
    workspace_modules: Vec<kova_core::WorkspaceModule>,
    /// Pinned *Changed files* section rendered above the scrollable physical worktree tree (`KOVA-098`).
    pinned_changed_files: PinnedChangedFilesModel,
    project_scroll: UniformListScrollHandle,
    structure: StructureModel,
    structure_scroll: UniformListScrollHandle,
    bottom_panel: BottomPanelModel,
    problems_scroll: UniformListScrollHandle,
    split_tree: SplitTree,
    panes: HashMap<PaneId, PaneState>,
    active_pane: PaneId,
    documents: HashMap<PathBuf, SharedBuffer>,
    /// Persistence state per open document, keyed like [`Self::documents`] (`KOVA-016`).
    doc_states: HashMap<PathBuf, DocumentState>,
    save_sink: Option<SaveSink>,
    /// Document-level message (open failure, missing save path); cleared by the next save.
    doc_notice: Option<(StatusKind, String)>,
    /// Configuration warning (e.g. invalid `settings.toml`); cleared by the next good reload.
    config_notice: Option<(StatusKind, String)>,
    window_title: String,
    status_bar: StatusBarState,
    pub(crate) focus_handle: FocusHandle,
    drag: Option<DragState>,
    syntax_engine: Option<Arc<SyntaxEngine>>,
    analysis_task: Option<Task<()>>,
    project_task: Option<Task<()>>,
    /// Recursive OS filesystem watcher for the active project/worktree root.
    fs_watcher: Option<(PathBuf, kova_config::ProjectFsWatcher)>,
    /// Background task forwarding debounced filesystem changes into silent tree refreshes.
    fs_watcher_task: Option<Task<()>>,
    /// Focus Mode snapshot and Islands / Tiling density (`KOVA-026`).
    focus_tiling: FocusTilingController,
    /// `JetBrains` keymap bridge with the chord session (`KOVA-026`).
    pub(crate) keymap: KeyDispatchLayer,
    /// Status bar hint of a pending chord prefix (`ctrl+w …`).
    pub(crate) chord_hint: Option<String>,
    /// Open Vim Ex / search command line.
    pub(crate) ex_line: Option<ExCommandLine>,
    /// Whether modal Vim editing is enabled for every editor.
    vim_enabled: bool,
    /// Last rendered window size in logical pixels (for directional focus navigation).
    viewport_px: (f32, f32),
    /// Document whose tabs `:wq` closes once its save succeeds.
    close_after_save: Option<PathBuf>,
    /// Interactive *Open Project* modal state (`KOVA-054`).
    open_project_modal: Option<OpenProjectModal>,
    /// Self-update modal and top banner state (`KOVA-072`).
    update_modal: UpdateModalModel,
    /// Host callback coordinating self-update checks, installs, and relaunch (`KOVA-072`).
    update_host_sink: Option<UpdateHostSink>,
    /// Pending *Save & Switch* batch-save state (`KOVA-054`).
    pending_project_switch: Option<PendingProjectSwitch>,
    /// Host callback coordinating `Recent Projects` and multi-window opens (`KOVA-054`).
    project_host_sink: Option<ProjectHostSink>,
    /// `Recent Projects` list pushed by the host (`KOVA-065`).
    recent_projects: Vec<kova_core::RecentProject>,
    /// Open titlebar project dropdown (`KOVA-065`).
    project_dropdown: Option<ProjectDropdownState>,
    /// Single-row 44px project worktree top bar model (`KOVA-097`).
    worktree_bar: WorktreeTopBarModel,
    /// Global cross-project `Blocked` agent queue (`⌘J`, `KOVA-097`).
    blocked_queue: BlockedQueueModel,
    /// `Finish` popover and `KOVA-093` confirmation state (`KOVA-097`).
    finish_menu: FinishMenuModel,
    /// `+ Task` (`⌘N`) new worktree modal (`KOVA-097`).
    new_task_modal: Option<NewTaskWorktreeModal>,
    /// Host callback routing worktree top-bar, blocked queue, and finish actions (`KOVA-097`).
    worktree_host_sink: Option<WorktreeHostSink>,
    /// Per-worktree Mini-Herdr right-panel model (`KOVA-103`).
    mini_herdr: crate::mini_herdr::MiniHerdrPanelModel,
    /// 3-state display mode (`Collapsed` | `Split` | `Maximized`) for the right terminal panel
    /// (`KOVA-122`).
    terminal_panel_state: TerminalPanelState,
    /// When `true`, maximizes the center code editor over both the left project tree and the right
    /// terminal panel (keeping only the far-left `PROJECTS` sidebar visible).
    editor_maximized: bool,
    /// User-dragged width of the right terminal panel in `Split` mode (`300 px ..= 70% viewport`,
    /// `KOVA-122`).
    right_terminal_width_px: f32,
    /// Host callback routing Mini-Herdr Agent/Shell actions, blocked Y/N, and `File:line` (`KOVA-103`).
    mini_herdr_host_sink: Option<crate::mini_herdr::MiniHerdrHostSink>,
    /// Per-worktree Batch Review stepper and comment basket store (`KOVA-100`).
    batch_review: crate::git::BatchReviewStore,
    /// Host callback routing Batch Review `Cmd+Enter` agent handoffs (`KOVA-100`).
    batch_review_host_sink: Option<crate::git::BatchReviewHostSink>,
    /// Bounds of the titlebar project pill captured at paint (dropdown anchor).
    project_pill_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Measured screen bounds of the active editor tab bar's Run Configuration button.
    run_config_btn_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Measured screen bounds of the open Run Configuration dropdown menu.
    run_config_menu_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Right-click context menu for project tiles in the left `Project Rail`.
    project_rail_context_menu: Option<ProjectRailContextMenu>,
    /// Measured screen bounds of the open Project Rail context menu.
    project_rail_menu_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Right-click context menu for linked worktree rows in the left `PROJECTS` sidebar.
    sidebar_worktree_context_menu: Option<project_sidebar::SidebarWorktreeContextMenu>,
    /// Measured screen bounds of the open sidebar worktree context menu.
    sidebar_worktree_menu_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Whether the Status Bar active ports popover is open (`KOVA-159`).
    ports_popover_open: bool,
    /// Measured screen bounds of the open Status Bar ports popover (`KOVA-159`).
    ports_popover_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Settings overlay state, created lazily on the first `Cmd+,` (`KOVA-029`).
    settings_view: Option<SettingsView>,
    /// Whether the Settings overlay is visible.
    settings_open: bool,
    /// Latest `settings.toml` snapshot delivered by the host watcher.
    settings_source: Option<SettingsSource>,
    /// Host writer persisting `settings.toml` off the UI thread.
    settings_sink: Option<DebugSink>,
    /// Settings currently applied to the workspace (diffed on every change).
    applied_settings: KovaSettings,
    /// `ui.show_status_bar`.
    show_status_bar: bool,
    /// Last `settings.toml` reload error, kept for a Settings view opened later.
    settings_error: Option<String>,
    /// Integrated PTY terminal, created on the first `Alt+F12` (`KOVA-039`).
    terminal: Option<(Entity<TerminalDock>, Subscription)>,
    /// Per-worktree PTY terminal docks shown in the right panel, keyed by physical worktree root
    /// (`KOVA-120`).
    /// Per-project snapshot cache for instant `<20 ms` Project Rail switching (`KOVA-137`).
    project_switch_cache: HashMap<PathBuf, ProjectSwitchCache>,
    worktree_terminals: HashMap<PathBuf, (Entity<TerminalDock>, Subscription)>,
    /// Maps each worktree root in `worktree_terminals` to its owning canonical project root
    /// so project-level attention badges aggregate across all worktrees (`KOVA-136`).
    worktree_terminal_owners: HashMap<PathBuf, PathBuf>,
    /// `JUnit` / `Cargo` *Test Runner* state (`KOVA-040`, `KOVA-058`).
    test_runner: TestRunnerModel,
    tests_scroll: UniformListScrollHandle,
    /// Host executor of test runs (BSP / Gradle / Maven / Cargo).
    test_sink: Option<TestRunSink>,
    /// Host executor of `Build Project` runs (`KOVA-058`).
    build_sink: Option<BuildRunSink>,
    /// Host callback cancelling active build/test runs (`KOVA-058`).
    cancel_run_sink: Option<CancelRunSink>,
    /// Scroll handle for the *Run* output log (`KOVA-058`).
    run_scroll: ScrollHandle,
    next_build_run_id: u64,
    active_build_run_id: Option<u64>,
    /// Host executor of the default project run (`▶`, `KOVA-083`).
    project_run_sink: Option<ProjectRunSink>,
    /// Active default project run id (`None` when idle).
    active_project_run_id: Option<u64>,
    /// Status of the last default project run (`None` before the first one).
    project_run_status: Option<ProjectRunStatus>,
    /// Per-worktree listening-service port badge (`KOVA-105`).
    active_port_badge: Option<kova_core::WorktreePortBadge>,
    /// Whether the *Run* panel currently shows the project run (vs. `Build Project`).
    run_panel_shows_project: bool,
    /// Cached `(root, label)` of the default run shown in the titlebar.
    project_run_label: std::cell::RefCell<Option<(PathBuf, String)>>,
    /// Shared `[[run_configurations]]` from the project `kova.toml`.
    run_configs: Vec<RunConfiguration>,
    /// Last `kova.toml` load / save error.
    run_configs_error: Option<String>,
    /// JVM debugger state (`KOVA-041`).
    debugger: DebuggerModel,
    /// Host executor of debug sessions (`kova_lsp_dap::dap`).
    debug_sink: Option<DebugCommandSink>,
    /// Sink receiving typed *Send Debug State* requests for `KOVA-106` (`KOVA-104`).
    debug_state_handoff_sink: Option<DebugStateHandoffSink>,
    /// Crash/Debug-to-Agent preview/confirmation modal state (`KOVA-106`).
    agent_handoff_modal: crate::agent_handoff::AgentHandoffModalModel,
    /// Host callback delivering confirmed Crash/Debug-to-Agent handoffs (`KOVA-106`).
    agent_handoff_sink: Option<crate::agent_handoff::AgentHandoffSink>,
    /// `.http` response panel shown right of the editor area once a request ran (`KOVA-042`).
    http_panel: Option<Entity<HttpResponseView>>,
    /// Lazily created `.http` request executor (owns its Tokio worker thread).
    http_executor: Option<HttpExecutor>,
    /// Discovered Git repository for the workspace (`KOVA-043`).
    git_repo: Option<Arc<GitRepository>>,
    /// All discovered Git repositories in the open workspace (1 for single-repo, N for multi-repo).
    workspace_git_repos: Vec<crate::git::WorkspaceGitRepo>,
    /// Host callback generating AI commit messages for staged changes (`KOVA-098`).
    ai_commit_message_sink: Option<crate::git::AiCommitMessageSink>,
    /// Background Git discovery task when opening a standalone file.
    git_discover_task: Option<Task<()>>,
    /// Background `Pull main` task initiated from the status bar (`KOVA-113`).
    pull_main_task: Option<Task<()>>,
    /// `Cmd+K` Commit panel entity and subscription (`KOVA-043`).
    commit_panel: Option<(Entity<CommitPanel>, Subscription)>,
    /// Whether the `Cmd+K` Commit modal overlay is open.
    commit_panel_open: bool,
    /// Floating *Git Branches* popup entity and subscription (`KOVA-060`).
    branches_popup: Option<(Entity<BranchesPopup>, Subscription)>,
    /// Whether the *Git Branches* modal overlay is open.
    branches_popup_open: bool,
    /// *Git Log* panel of the *Commit* dock and its subscription (`KOVA-080`).
    git_log_panel: Option<(Entity<GitLogPanel>, Subscription)>,
    /// Active `Changes | Log` tab of the *Commit* dock (`KOVA-080`).
    commit_dock_tab: CommitDockTab,
    /// Whether the inline Commit message box in the left Git dock is focused.
    commit_dock_message_focused: bool,
    /// Whether `Amend` mode is toggled on in the left Git dock.
    commit_dock_amend: bool,
    /// Whether the `Changes` group in the left Commit dock is collapsed.
    commit_changes_collapsed: bool,
    /// Whether the `Unversioned Files` group in the left Commit dock is collapsed.
    commit_unversioned_collapsed: bool,
    /// Background task reloading unmodified open files after a branch change (`KOVA-060`).
    branch_reload_task: Option<Task<()>>,
    /// *Search Everywhere* (`Shift+Shift`) modal overlay (`KOVA-050`).
    search_everywhere: SearchEverywhereModal,
    /// In-flight background JS/TS/TSX symbol indexer for *Search Everywhere* (`KOVA-132`).
    search_symbol_index_task: Option<Task<()>>,
    /// *Find in Files* (`Cmd+Shift+F` / `Ctrl+Shift+F`) modal overlay (`KOVA-053`).
    find_in_files: FindInFilesModal,
    /// In-flight background search task for *Find in Files*.
    find_in_files_task: Option<Task<()>>,
    /// MRU list of visited/opened document keys (`Cmd+E` / `Ctrl+E`).
    recent_files: Vec<PathBuf>,
    /// Explicitly selected run configuration for `▶` / `run.run_last`.
    last_run: Option<LastRunTarget>,
    /// Last test run (never repeated by `▶`).
    last_test_run: Option<LastTestRun>,
    /// Back/Forward cursor jump history (`KOVA-051`).
    nav_history: NavigationHistory,
    /// Host symbol definition resolver (Level 1 + LSP/Vineflower, `KOVA-051`).
    definition_sink: Option<DefinitionSink>,
    next_definition_request_id: u64,
    pending_definition_request: Option<(u64, NavLocation)>,
    queued_go_to_definition_byte: Option<usize>,
    /// Document keys opened in read-only mode (decompiled / external library sources).
    read_only_docs: HashSet<PathBuf>,
    /// Floating code-completion popup state (`KOVA-052`).
    completion_popup: CompletionPopupState,
    completion_scroll: UniformListScrollHandle,
    completion_sink: Option<CompletionSink>,
    /// Per-document diagnostic tiers (`KOVA-076`).
    document_diagnostics: diagnostics::DiagnosticsByDocument,
    /// Merged diagnostics per document, cached for tabs and new editors (`KOVA-076`).
    merged_diagnostics: HashMap<PathBuf, Vec<kova_core::diagnostics::EditorDiagnostic>>,
    /// Host resolver for instant local semantic analysis (`KOVA-076`).
    local_analysis_sink: Option<crate::document::LocalAnalysisSink>,
    next_local_analysis_request_id: u64,
    /// Latest local analysis request per document key (stale replies are dropped).
    pending_local_analysis: HashMap<PathBuf, u64>,
    next_completion_request_id: u64,
    pending_completion_request_id: Option<u64>,
    pending_completion_trigger: Option<CompletionTriggerKind>,
    completion_origin: Option<(PaneId, TabId)>,
    /// Floating Quick Documentation card state (`KOVA-075`).
    hover_doc_sink: Option<HoverDocSink>,
    hover_doc_popup: HoverPopupState,
    next_hover_doc_request_id: u64,
    pending_hover_doc_request_id: Option<u64>,
    pending_hover_doc_trigger: Option<HoverDocTrigger>,
    pending_hover_doc_anchor_byte: Option<usize>,
    /// Hovered identifier or diagnostic span of the pending request (`KOVA-076`).
    pending_hover_doc_range: Option<Range<usize>>,
    hover_doc_scroll: ScrollHandle,
    hover_doc_card_hovered: bool,
    hover_doc_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    hover_doc_dismiss_epoch: u64,
    hover_doc_origin: Option<(PaneId, TabId)>,
    /// Floating Parameter Info tooltip state (`KOVA-077`).
    parameter_info_sink: Option<ParameterInfoSink>,
    parameter_info_popup: ParameterInfoState,
    next_parameter_info_request_id: u64,
    pending_parameter_info_request_id: Option<u64>,
    parameter_info_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    parameter_info_origin: Option<(PaneId, TabId)>,
    /// Floating Quick Fix (`Alt+Enter`) popup state (`KOVA-081`).
    quick_fix_popup: QuickFixPopupState,
    quick_fix_sink: Option<QuickFixSink>,
    quick_fix_execute_sink: Option<QuickFixExecuteSink>,
    next_quick_fix_request_id: u64,
    pending_quick_fix_request_id: Option<u64>,
    quick_fix_origin: Option<(PaneId, TabId)>,
    refactor_popup: RefactorPopupState,
    refactor_origin: Option<(PaneId, TabId)>,
    /// Per-console read-only execution overrides (`UI Spec §4.4`).
    console_read_only: HashSet<PathBuf>,
    /// Whether the cursor is currently hovering the left `Project` island (`KOVA-055`).
    project_dock_hovered: bool,
    /// User-dragged width of the expanded left Project & Worktree sidebar (`160 px ..= 440 px`).
    pub(super) project_sidebar_width_px: f32,
    /// Headless state of the expandable Project & Worktree sidebar (collapses to 48 px rail).
    project_rail: ProjectRailModel,
    /// Cached worktree lists for non-active projects expanded in the left sidebar.
    sidebar_worktrees_cache: HashMap<PathBuf, Vec<project_sidebar::SidebarWorktreeEntry>>,
    /// Project roots currently loading their worktree lists in the background.
    sidebar_worktrees_loading: HashSet<PathBuf>,
    /// Deferred worktree root to activate right after switching to another project from the sidebar.
    pending_worktree_switch: Option<PathBuf>,
    /// Inline `+` (*New File / New Folder*) modal state and bounds (`KOVA-055`).
    new_item_modal: NewProjectItemModal,
    /// Whether the `Project` header `Options (⋮)` popover is open (`KOVA-055`).
    project_options_open: bool,
    project_options_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    project_options_btn_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Floating right-click context menu overlay (`KOVA-063`).
    context_menu: Option<ContextMenuState>,
    git_context_prompt: Option<context_menu::GitPromptState>,
    /// Automatically reveal the active editor file in the `Project` tree when switching tabs.
    always_select_opened_file: bool,
    /// Draw vertical indent guide lines inside the `Project` tree (off by default).
    pub(crate) show_indent_guides: bool,
    /// Headless `Database` & Schema Explorer tree model (`KOVA-067`).
    pub(crate) db_explorer: DatabaseExplorerModel,
    /// Maven / Gradle project tree and toolbar options (`KOVA-087`).
    build_tools: BuildToolsState,
    /// Scroll handle for the virtualized `Database` tree (`KOVA-067`).
    pub(crate) db_scroll: UniformListScrollHandle,
    /// Active `+ Add Data Source` / `Data Source Properties` modal dialog (`KOVA-067`).
    pub(crate) add_source_modal: Option<AddDataSourceModal>,
    /// Async host callback handling database commands (`KOVA-067`, `KOVA-068` & `KOVA-069`).
    db_sink: Option<DatabaseCommandSink>,
    /// Callback routing sanitized DDL payloads to the captured worktree's agent (`KOVA-107`).
    ddl_agent_sink: Option<DdlAgentSink>,
    /// Callback routing sanitized DB Results / EXPLAIN payloads to the active worktree's agent (`KOVA-109`).
    db_result_agent_sink: Option<DbResultAgentSink>,
    /// Monotonic counter for `TestConnection` requests (`KOVA-067`).
    pub(crate) next_db_test_request_id: u64,
    /// `Database Results` SQL data grid state (`KOVA-069`).
    db_results: DatabaseResultsModel,
    /// Virtualized scroll handle for the `Database Results` `uniform_list`.
    db_grid_scroll: UniformListScrollHandle,
    /// Whether the `Export ▾` popover inside `Database Results` is open.
    db_export_menu_open: bool,
    /// Active connection entered inside Database Studio (`None` = full-screen Connections Launcher).
    db_studio_active_source: Option<DataSourceId>,
    /// Active tab selected inside dedicated Database Studio mode (`⌘6`).
    db_studio_active_tab: Option<db_studio::DbStudioTab>,
    /// Vertical split layout mode for Database Studio SQL Console (`SQL | Split | Grid`).
    db_studio_console_layout: db_studio::DbStudioConsoleLayout,
    /// Last non-database Code tab active before entering Database Studio, restored on `⌘1`.
    last_code_tab_id: Option<TabId>,
    /// Per-document Query Console state (keyed by virtual `kova-console://...` or `.sql` path) (`KOVA-068`).
    query_consoles: HashMap<PathBuf, QueryConsoleState>,
    next_query_console_id: u64,
    next_sql_execution_id: u64,
    /// In-flight SQL executions tracked for Query History recording on completion.
    pending_sql_executions: HashMap<u64, PendingSqlExecution>,
    /// LIFO history of executed SQL queries (`⌘⌥E` / `Ctrl+Alt+E`).
    query_history: QueryHistoryStore,
    /// Floating SQL Query History modal state.
    query_history_overlay: QueryHistoryOverlay,
    query_history_scroll: UniformListScrollHandle,
}

#[derive(Debug, Clone)]
struct PendingSqlExecution {
    console_path: PathBuf,
    worktree_id: Option<kova_core::WorktreeId>,
    source_id: String,
    source_name: String,
    schema: Option<String>,
    sql: String,
    started_at_ms: u64,
}

impl fmt::Debug for WorkspaceShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceShell")
            .field("metrics", &self.metrics)
            .field("first_frame_scheduled", &self.first_frame_scheduled)
            .field("exit_after_first_frame", &self.exit_after_first_frame)
            .field("has_on_first_frame", &self.on_first_frame.is_some())
            .field("project", &self.project)
            .field("dock_layout", &self.dock_layout)
            .field("split_tree", &self.split_tree)
            .field("active_pane", &self.active_pane)
            .finish_non_exhaustive()
    }
}

impl WorkspaceShell {
    /// Creates a new [`WorkspaceShell`] anchored to `process_start` for cold-start telemetry.
    #[must_use]
    pub fn new(process_start: Instant, cx: &mut Context<'_, Self>) -> Self {
        Self::with_probe(process_start, false, None, cx)
    }

    /// Creates a [`WorkspaceShell`] with optional automated probe exit and completion hook.
    ///
    /// The constructor only builds in-memory state (welcome document and demo project tree);
    /// a real project directory set via [`Self::with_project_root`] is scanned off-thread after
    /// the first frame so the `< 120 ms` cold-start budget is never blocked by disk I/O.
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "flat field-by-field initialisation of the workspace shell state"
    )]
    pub fn with_probe(
        process_start: Instant,
        exit_after_first_frame: bool,
        on_first_frame: Option<FirstFrameCallback>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let root_pane = PaneId(1);
        let (welcome_path, panes, documents, doc_states, project_tree) =
            Self::initial_welcome_workspace(root_pane, cx);

        Self {
            process_start,
            metrics: StartupMetrics::new(),
            first_frame_scheduled: false,
            exit_after_first_frame,
            on_first_frame,
            project: ActiveProject::unloaded("kova-orders"),
            active_worktree: None,
            active_project_root: None,
            worktree_snapshots: HashMap::new(),
            document_modes: HashMap::new(),
            tab_bar_run_widget: TabBarRunWidgetModel::default(),
            session_ready: false,
            session_workspace_hash: None,
            pending_expanded_dirs: None,
            dock_layout: DockLayoutState::default(),
            project_tree,
            pinned_changed_files: PinnedChangedFilesModel::new(),
            project_scroll: UniformListScrollHandle::new(),
            structure: StructureModel::default(),
            structure_scroll: UniformListScrollHandle::new(),
            bottom_panel: BottomPanelModel::default(),
            problems_scroll: UniformListScrollHandle::new(),
            split_tree: SplitTree::new(root_pane),
            panes,
            active_pane: root_pane,
            documents,
            doc_states,
            save_sink: None,
            doc_notice: None,
            config_notice: None,
            window_title: String::new(),
            status_bar: StatusBarState {
                vim_mode: VimModeBadge::Off,
                ..StatusBarState::default()
            },
            focus_handle: cx.focus_handle(),
            drag: None,
            syntax_engine: None,
            analysis_task: None,
            project_task: None,
            fs_watcher: None,
            fs_watcher_task: None,
            focus_tiling: FocusTilingController::new(),
            keymap: KeyDispatchLayer::new(kova_core::Platform::current()),
            chord_hint: None,
            ex_line: None,
            vim_enabled: false,
            viewport_px: (1440.0, 900.0),
            close_after_save: None,
            open_project_modal: None,
            update_modal: UpdateModalModel::new(),
            update_host_sink: None,
            pending_project_switch: None,
            project_host_sink: None,
            recent_projects: Vec::new(),
            project_dropdown: None,
            worktree_bar: WorktreeTopBarModel::new(),
            blocked_queue: BlockedQueueModel::new(),
            finish_menu: FinishMenuModel::new(),
            new_task_modal: None,
            worktree_host_sink: None,
            mini_herdr: {
                let mut model = crate::mini_herdr::MiniHerdrPanelModel::new();
                model.set_open(true);
                model
            },
            terminal_panel_state: TerminalPanelState::default(),
            editor_maximized: false,
            right_terminal_width_px: mini_herdr::RIGHT_TERMINAL_DEFAULT_WIDTH_PX,
            mini_herdr_host_sink: None,
            batch_review: crate::git::BatchReviewStore::new(),
            batch_review_host_sink: None,
            project_pill_bounds: Rc::new(Cell::new(None)),
            run_config_btn_bounds: Rc::new(Cell::new(None)),
            run_config_menu_bounds: Rc::new(Cell::new(None)),
            project_rail_context_menu: None,
            project_rail_menu_bounds: Rc::new(Cell::new(None)),
            sidebar_worktree_context_menu: None,
            sidebar_worktree_menu_bounds: Rc::new(Cell::new(None)),
            ports_popover_open: false,
            ports_popover_bounds: Rc::new(Cell::new(None)),
            settings_view: None,
            settings_open: false,
            settings_source: None,
            settings_sink: None,
            applied_settings: KovaSettings::default(),
            show_status_bar: true,
            settings_error: None,
            terminal: None,
            workspace_modules: Vec::new(),
            project_switch_cache: HashMap::new(),
            worktree_terminals: HashMap::new(),
            worktree_terminal_owners: HashMap::new(),
            test_runner: TestRunnerModel::default(),
            tests_scroll: UniformListScrollHandle::new(),
            test_sink: None,
            build_sink: None,
            cancel_run_sink: None,
            run_scroll: ScrollHandle::new(),
            next_build_run_id: 0,
            active_build_run_id: None,
            project_run_sink: None,
            active_project_run_id: None,
            project_run_status: None,
            active_port_badge: None,
            run_panel_shows_project: false,
            project_run_label: std::cell::RefCell::new(None),
            run_configs: Vec::new(),
            run_configs_error: None,
            debugger: DebuggerModel::default(),
            debug_sink: None,
            debug_state_handoff_sink: None,
            agent_handoff_modal: crate::agent_handoff::AgentHandoffModalModel::new(),
            agent_handoff_sink: None,
            http_panel: None,
            http_executor: None,
            git_repo: None,
            workspace_git_repos: Vec::new(),
            ai_commit_message_sink: None,
            git_discover_task: None,
            pull_main_task: None,
            commit_panel: None,
            commit_panel_open: false,
            branches_popup: None,
            branches_popup_open: false,
            git_log_panel: None,
            commit_dock_tab: CommitDockTab::default(),
            commit_dock_message_focused: false,
            commit_dock_amend: false,
            commit_changes_collapsed: false,
            commit_unversioned_collapsed: false,
            branch_reload_task: None,
            search_everywhere: SearchEverywhereModal::new(cx.focus_handle()),
            search_symbol_index_task: None,
            find_in_files: FindInFilesModal::new(cx.focus_handle()),
            find_in_files_task: None,
            recent_files: vec![welcome_path],
            last_run: None,
            last_test_run: None,
            nav_history: NavigationHistory::new(),
            definition_sink: None,
            next_definition_request_id: 1,
            pending_definition_request: None,
            queued_go_to_definition_byte: None,
            read_only_docs: HashSet::new(),
            completion_popup: CompletionPopupState::new(),
            completion_scroll: UniformListScrollHandle::new(),
            completion_sink: None,
            document_diagnostics: HashMap::new(),
            merged_diagnostics: HashMap::new(),
            local_analysis_sink: None,
            next_local_analysis_request_id: 1,
            pending_local_analysis: HashMap::new(),
            next_completion_request_id: 1,
            pending_completion_request_id: None,
            pending_completion_trigger: None,
            completion_origin: None,
            hover_doc_sink: None,
            hover_doc_popup: HoverPopupState::new(),
            next_hover_doc_request_id: 1,
            pending_hover_doc_request_id: None,
            pending_hover_doc_trigger: None,
            pending_hover_doc_anchor_byte: None,
            pending_hover_doc_range: None,
            hover_doc_scroll: ScrollHandle::new(),
            hover_doc_card_hovered: false,
            hover_doc_bounds: Rc::new(Cell::new(None)),
            hover_doc_dismiss_epoch: 0,
            hover_doc_origin: None,
            parameter_info_sink: None,
            parameter_info_popup: ParameterInfoState::new(),
            next_parameter_info_request_id: 1,
            pending_parameter_info_request_id: None,
            parameter_info_bounds: Rc::new(Cell::new(None)),
            parameter_info_origin: None,
            quick_fix_popup: QuickFixPopupState::new(),
            quick_fix_sink: None,
            quick_fix_execute_sink: None,
            next_quick_fix_request_id: 1,
            pending_quick_fix_request_id: None,
            quick_fix_origin: None,
            refactor_popup: RefactorPopupState::new(),
            refactor_origin: None,
            console_read_only: HashSet::new(),
            project_dock_hovered: false,
            project_sidebar_width_px: crate::dock::PROJECT_SIDEBAR_EXPANDED_WIDTH_PX,
            project_rail: ProjectRailModel::default(),
            sidebar_worktrees_cache: HashMap::new(),
            sidebar_worktrees_loading: HashSet::new(),
            pending_worktree_switch: None,
            new_item_modal: NewProjectItemModal::default(),
            project_options_open: false,
            project_options_bounds: Rc::new(Cell::new(None)),
            project_options_btn_bounds: Rc::new(Cell::new(None)),
            context_menu: None,
            git_context_prompt: None,
            always_select_opened_file: false,
            show_indent_guides: false,
            db_explorer: DatabaseExplorerModel::new(),
            build_tools: BuildToolsState::default(),
            db_scroll: UniformListScrollHandle::new(),
            add_source_modal: None,
            db_sink: None,
            ddl_agent_sink: None,
            db_result_agent_sink: None,
            next_db_test_request_id: 1,
            db_results: DatabaseResultsModel::new(),
            db_grid_scroll: UniformListScrollHandle::new(),
            db_export_menu_open: false,
            db_studio_active_source: None,
            db_studio_active_tab: None,
            db_studio_console_layout: db_studio::DbStudioConsoleLayout::Split,
            last_code_tab_id: None,
            query_consoles: HashMap::new(),
            next_query_console_id: 1,
            next_sql_execution_id: 1,
            pending_sql_executions: HashMap::new(),
            query_history: QueryHistoryStore::new(),
            query_history_overlay: QueryHistoryOverlay::new(),
            query_history_scroll: UniformListScrollHandle::new(),
        }
    }

    #[allow(
        clippy::type_complexity,
        reason = "internal tuple returning the initial welcome workspace collections"
    )]
    fn initial_welcome_workspace(
        root_pane: PaneId,
        cx: &mut Context<'_, Self>,
    ) -> (
        PathBuf,
        HashMap<PaneId, PaneState>,
        HashMap<PathBuf, SharedBuffer>,
        HashMap<PathBuf, DocumentState>,
        ProjectTreeModel,
    ) {
        let welcome_path = PathBuf::from(WELCOME_DOCUMENT_PATH);
        let welcome = cx.new(|cx| {
            let mut editor = EditorView::welcome_demo(cx);
            editor.set_language_hint(SourceLanguageKind::from_path(&welcome_path));
            editor
        });
        let welcome_buffer = welcome.read(cx).shared_buffer();

        let mut pane = PaneState::new(root_pane);
        let tab = pane.tabs.open_or_focus(
            Some(&welcome_path),
            file_title(&welcome_path),
            language_label(&welcome_path),
        );
        let subscription = Self::subscribe_editor(&welcome, root_pane, tab, cx);
        pane.editors.insert(tab, welcome);
        pane.subscriptions.insert(tab, subscription);

        let mut panes = HashMap::new();
        panes.insert(root_pane, pane);
        let mut doc_states = HashMap::new();
        // The welcome buffer has no file on disk: `Cmd+S` asks for a path (*Save As*).
        doc_states.insert(
            welcome_path.clone(),
            DocumentState::opened(None, welcome_buffer.version().as_u64(), false),
        );
        let mut documents = HashMap::new();
        documents.insert(welcome_path.clone(), welcome_buffer);

        let mut project_tree = ProjectTreeModel::from_nodes(demo_project_nodes());
        project_tree.reveal_path(Path::new(WELCOME_DOCUMENT_PATH));
        (welcome_path, panes, documents, doc_states, project_tree)
    }

    /// Sets the project directory whose tree is loaded asynchronously after the first frame.
    #[must_use]
    pub fn with_project_root(mut self, root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        self.active_project_root = Some(root.clone());
        self.project.set_root(root.clone());
        self.build_tools.reload(Some(root));
        self.sync_project_rail();
        self
    }

    /// Canonical project root that stays stable even when a linked worktree is active.
    pub(super) fn canonical_project_root(&self) -> Option<&Path> {
        self.active_project_root
            .as_deref()
            .or_else(|| self.project.root())
    }

    /// Canonical project display name (never replaced by a linked worktree directory name).
    pub(super) fn canonical_project_name(&self) -> String {
        self.canonical_project_root().map_or_else(
            || self.project.name().to_owned(),
            kova_core::project_display_name,
        )
    }

    /// Synchronizes the 48 px Project Rail model with the active and recent projects.
    pub(super) fn sync_project_rail(&mut self) {
        let active_root = self.canonical_project_root().map(Path::to_path_buf);
        let active_branch = self.status_bar.git_branch.clone();
        let is_running = self.is_any_run_active();
        self.project_rail.sync_projects(
            active_root.as_deref(),
            Some(active_branch.as_str()),
            &self.recent_projects,
            is_running,
        );
    }

    /// Opens or focuses the Maven / Gradle `BuildTools` view in the center editor host (`KOVA-096`).
    ///
    /// Never opens a right dock column or switches the mutually exclusive left-panel mode.
    pub fn open_build_tools_in_center_host(
        &mut self,
        entry_point: BuildToolsEntryPoint,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.build_tools.reload(self.project.root_owned());
        let pane_id = self.active_pane;
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            let tab_id =
                open_build_tools_in_center_tabs(&mut pane.tabs, &mut self.dock_layout, entry_point);
            pane.build_tools_tabs.insert(tab_id);
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    /// The project shown in this window.
    #[must_use]
    pub const fn project(&self) -> &ActiveProject {
        &self.project
    }

    /// Returns the [`EditorView`] of the active tab in the active split pane, if any.
    #[must_use]
    pub fn active_editor(&self) -> Option<&Entity<EditorView>> {
        self.panes
            .get(&self.active_pane)
            .and_then(PaneState::active_editor)
    }

    /// Returns the current [`StartupMetrics`] captured by this shell.
    #[must_use]
    pub const fn metrics(&self) -> &StartupMetrics {
        &self.metrics
    }

    /// Returns a reference to the [`DockLayoutState`].
    #[must_use]
    pub const fn dock_layout(&self) -> &DockLayoutState {
        &self.dock_layout
    }

    /// Returns a mutable reference to the [`DockLayoutState`].
    pub const fn dock_layout_mut(&mut self) -> &mut DockLayoutState {
        &mut self.dock_layout
    }

    /// Returns the [`TabGroupModel`] of the active split pane.
    #[must_use]
    pub fn active_tabs(&self) -> Option<&TabGroupModel> {
        self.panes.get(&self.active_pane).map(|pane| &pane.tabs)
    }

    /// Returns a reference to the editor [`SplitTree`].
    #[must_use]
    pub const fn split_tree(&self) -> &SplitTree {
        &self.split_tree
    }

    /// Returns the id of the active split pane.
    #[must_use]
    pub const fn active_pane(&self) -> PaneId {
        self.active_pane
    }

    /// Returns a reference to the [`StatusBarState`].
    #[must_use]
    pub const fn status_bar(&self) -> &StatusBarState {
        &self.status_bar
    }

    /// Feeds the modal Vim state from `kova_core` (`None` = Vim disabled) into the status bar.
    pub fn set_vim_status(
        &mut self,
        status: Option<&kova_core::vim::VimStatus>,
        cx: &mut Context<'_, Self>,
    ) {
        self.status_bar.vim_mode = VimModeBadge::from_status(status);
        self.status_bar.vim_sequence = status.map(|s| s.pending.clone()).unwrap_or_default();
        cx.notify();
    }

    fn complete_first_frame(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.metrics.cold_start_duration.is_some() {
            return;
        }

        let elapsed = self.process_start.elapsed();
        // Sample RSS only after the first frame is submitted so memory probing stays off the critical path.
        let rss_bytes = current_process_rss_bytes().ok();
        self.metrics.record_first_frame(elapsed, rss_bytes);

        if let Some(callback) = self.on_first_frame.take() {
            callback(&self.metrics);
        }

        if self.exit_after_first_frame {
            // Defer quitting until after the current frame cycle finishes cleanly.
            window.defer(cx, |_, cx| {
                cx.quit();
            });
            return;
        }

        if let Some(editor) = self.active_editor() {
            window.focus(editor.read(cx).focus_handle());
        }
        self.load_project(cx);
        if let Some(root) = self.project.root_owned() {
            self.emit_project_host(ProjectHostCommand::LoadSession(root));
        }
        self.refresh_analysis(Duration::ZERO, cx);
        cx.notify();
    }

    // ---------------------------------------------------------------------------------------
    // Async project loading and kova_syntax analysis
    // ---------------------------------------------------------------------------------------

    fn load_project(&mut self, cx: &mut Context<'_, Self>) {
        self.load_project_with_mode(false, cx);
    }

    /// Silently refreshes the active worktree's file tree, Git repository/status, and run
    /// configurations in the background without flipping `ActiveProject` into `Loading` (so a
    /// restored snapshot stays visible with zero `Loading…` flicker, `KOVA-123`).
    pub(super) fn refresh_worktree_in_background(&mut self, cx: &mut Context<'_, Self>) {
        self.load_project_with_mode(true, cx);
    }

    /// Ensures a recursive OS filesystem watcher is active for `root`, triggering silent
    /// background tree + Git status refreshes whenever external files are added, renamed, or deleted.
    fn ensure_project_fs_watcher(&mut self, root: &Path, cx: &mut Context<'_, Self>) {
        if self
            .fs_watcher
            .as_ref()
            .is_some_and(|(watched, _)| watched == root)
        {
            return;
        }
        self.fs_watcher = None;
        self.fs_watcher_task = None;

        let Ok((watcher, rx)) = kova_config::ProjectFsWatcher::watch(
            root.to_path_buf(),
            kova_config::DEFAULT_PROJECT_FS_DEBOUNCE,
        ) else {
            return;
        };
        let watched_root = root.to_path_buf();
        self.fs_watcher = Some((watched_root.clone(), watcher));
        self.fs_watcher_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let rx_clone = Arc::clone(&rx);
                let changed = cx
                    .background_executor()
                    .spawn(async move { rx_clone.recv_blocking() })
                    .await;
                if !changed {
                    break;
                }
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.project.root() == Some(watched_root.as_path()) {
                            this.refresh_worktree_in_background(cx);
                        }
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        }));
    }

    #[allow(
        clippy::too_many_lines,
        reason = "coordinates background project scan, module discovery, and UI hydration"
    )]
    fn load_project_with_mode(&mut self, silent: bool, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root_owned() else {
            return;
        };
        if silent
            && self.project_task.is_some()
            && matches!(
                self.project.phase(),
                kova_core::project::ProjectPhase::Loading
            )
        {
            return;
        }
        self.ensure_project_fs_watcher(&root, cx);
        let generation = if silent {
            self.project.generation()
        } else {
            let Some(generation) = self.project.begin_load() else {
                return;
            };
            generation
        };
        let active_worktree_id = self.active_worktree_id();
        let pinned_epoch = if silent {
            self.pinned_changed_files
                .next_epoch_for_worktree(active_worktree_id.clone())
        } else {
            self.pinned_changed_files
                .reset_for_worktree(active_worktree_id.clone())
        };
        let scan = cx.background_executor().spawn(async move {
            let options = ProjectScanOptions {
                include_git_ignored: true,
                ignored_max_depth: 16,
                ..ProjectScanOptions::default()
            };
            let tree = scan_project(&root, &options)
                .map(|tree| ProjectTreeModel::from_project_tree_with_root(&tree, Some(&root)));
            let workspace_git_repos = git::discover_workspace_git_repos(&root);
            let changed_files = workspace_git_repos
                .first()
                .and_then(|entry| entry.repo.status().ok())
                .unwrap_or_default();
            let configured_modules = ProjectConfigDocument::load_optional(&root)
                .ok()
                .flatten()
                .map(|doc| doc.modules().to_vec())
                .unwrap_or_default();
            let workspace_modules =
                kova_core::discover_workspace_modules(&root, &configured_modules);
            let run_configs = load_run_configurations(&root);
            let mut build_tools_state = BuildToolsState::default();
            build_tools_state.reload(Some(root.clone()));
            (
                root,
                tree,
                workspace_git_repos,
                changed_files,
                run_configs,
                build_tools_state,
                workspace_modules,
            )
        });
        self.project_task = Some(cx.spawn(async move |this, cx| {
            let (
                root,
                tree,
                workspace_git_repos,
                changed_files,
                run_configs,
                build_tools_state,
                workspace_modules,
            ) = scan.await;
            this.update(cx, |this, cx| {
                this.project_task = None;
                let outcome = tree.as_ref().map(|_| ()).map_err(ToString::to_string);
                if !this.project.finish_load(generation, outcome) {
                    // The user switched project while this scan ran: drop the stale result.
                    return;
                }
                let prev_scope = this.project_tree.scope_prefix().map(Path::to_path_buf);
                let prev_selected = silent
                    .then(|| {
                        this.project_tree
                            .visible_row(this.project_tree.selected_index())
                            .map(|node| node.path.clone())
                    })
                    .flatten();
                let prev_filter = silent
                    .then(|| this.project_tree.filter_query().to_owned())
                    .filter(|q| !q.is_empty());
                match tree {
                    Ok(mut tree) => {
                        tree.set_show_git_ignored(this.project_tree.show_git_ignored());
                        if let Some(expanded) = this.pending_expanded_dirs.take() {
                            tree.apply_expanded_dirs(&expanded);
                        } else if silent && this.project_tree.node_count() > 0 {
                            let expanded = this.project_tree.expanded_dir_paths();
                            tree.apply_expanded_dirs(&expanded);
                        }
                        if let Some(scope) = prev_scope
                            && workspace_modules.iter().any(|m| m.relative_path == scope)
                        {
                            tree.set_scope_prefix(Some(scope));
                        }
                        if let Some(filter) = prev_filter {
                            tree.set_filter(&filter);
                        }
                        if let Some(selected) = prev_selected {
                            tree.select_visible_path(&selected);
                        }
                        this.test_runner
                            .set_project_files(tree.file_paths().map(Path::to_path_buf).collect());
                        this.project_tree = tree;
                    }
                    Err(err) => this
                        .bottom_panel
                        .run_logs
                        .push(format!("Project scan failed: {err}")),
                }
                if !silent
                    || this.build_tools.root() != Some(root.as_path())
                    || this.build_tools.execution_root() != build_tools_state.execution_root()
                {
                    this.build_tools = build_tools_state;
                }
                let stack_labels: Vec<String> =
                    kova_core::distinct_module_stacks(&workspace_modules)
                        .into_iter()
                        .map(str::to_owned)
                        .collect();
                this.project_rail
                    .set_project_module_stacks(&root, stack_labels.clone());
                if let Some(canonical_root) = this.active_project_root.clone() {
                    this.project_rail
                        .set_project_module_stacks(&canonical_root, stack_labels);
                }
                this.workspace_modules = workspace_modules;
                this.apply_run_configurations(run_configs);
                this.set_workspace_git_repos(workspace_git_repos, cx);
                let _applied = this.pinned_changed_files.apply_status(
                    active_worktree_id.as_ref(),
                    pinned_epoch,
                    changed_files,
                );
                cx.notify();
            })
            .ok();
        }));
    }

    fn active_document(&self) -> Option<(PathBuf, BufferSnapshot)> {
        let pane = self.panes.get(&self.active_pane)?;
        let path = pane.tabs.active_tab()?.path.clone()?;
        let buffer = self.documents.get(&path)?;
        Some((path, buffer.snapshot()))
    }

    fn refresh_analysis(&mut self, debounce: Duration, cx: &mut Context<'_, Self>) {
        let Some((path, snapshot)) = self.active_document() else {
            self.structure = StructureModel::default();
            self.bottom_panel.set_problems(Vec::new());
            self.analysis_task = None;
            return;
        };
        let document = self.documents.get(&path).cloned();
        let Some(language) = detect_language(&path) else {
            self.structure = StructureModel::default();
            self.bottom_panel.set_problems(Vec::new());
            self.analysis_task = None;
            if let Some(document) = document.as_ref() {
                self.push_editor_syntax(document, None, cx);
            }
            return;
        };
        let engine = self.syntax_engine.clone();
        let executor = cx.background_executor().clone();
        let file_label = path.to_string_lossy().into_owned();
        let diag_key = path.clone();
        self.analysis_task = Some(cx.spawn(async move |this, cx| {
            if !debounce.is_zero() {
                executor.timer(debounce).await;
            }
            let result = executor
                .spawn(async move { analyze_document(engine, language, &snapshot, &file_label) })
                .await;
            this.update(cx, |this, cx| {
                if result.engine.is_some() {
                    this.syntax_engine = result.engine;
                }
                this.structure = result.structure;
                this.bottom_panel.set_problems(result.problems);
                if let (Some(document), Some(syntax)) = (document.as_ref(), result.syntax) {
                    this.push_editor_syntax(document, Some(&syntax), cx);
                }
                this.set_syntax_diagnostics(&diag_key, result.syntax_diagnostics, cx);
                this.request_local_analysis(&diag_key);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Delivers a syntax snapshot to every editor (in any split) showing `document`.
    fn push_editor_syntax(
        &self,
        document: &SharedBuffer,
        syntax: Option<&Arc<EditorSyntax>>,
        cx: &mut Context<'_, Self>,
    ) {
        for state in self.panes.values() {
            for editor in state.editors.values() {
                if editor.read(cx).shared_buffer().same_document(document) {
                    let syntax = syntax.cloned();
                    editor.update(cx, |editor, cx| editor.set_syntax(syntax, cx));
                }
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // Documents, tabs and splits
    // ---------------------------------------------------------------------------------------

    fn subscribe_editor(
        editor: &Entity<EditorView>,
        pane: PaneId,
        tab: TabId,
        cx: &mut Context<'_, Self>,
    ) -> Subscription {
        cx.subscribe(editor, move |this, editor, event: &EditorEvent, cx| {
            this.on_editor_event(pane, tab, &editor, event, cx);
        })
    }

    #[allow(
        clippy::too_many_lines,
        reason = "flat match dispatching EditorEvent variants to shell controllers"
    )]
    fn on_editor_event(
        &mut self,
        pane: PaneId,
        tab: TabId,
        editor: &Entity<EditorView>,
        event: &EditorEvent,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            EditorEvent::Focused => {
                if self.completion_origin != Some((pane, tab)) {
                    self.close_completion_popup(cx);
                }
                if self.hover_doc_origin != Some((pane, tab)) {
                    self.close_hover_doc(cx);
                }
                if self.parameter_info_origin != Some((pane, tab)) {
                    self.close_parameter_info(cx);
                }
                if self.quick_fix_origin != Some((pane, tab)) {
                    self.close_quick_fix_popup(cx);
                }
                if self.refactor_origin != Some((pane, tab)) {
                    self.close_refactor_popup(cx);
                }
                if let Some(state) = self.panes.get_mut(&pane) {
                    state.tabs.select_tab(tab);
                }
                self.set_active_pane(pane, cx);
                self.dock_layout.focus(FocusedRegion::EditorPane(pane));
                cx.notify();
            }
            EditorEvent::Edited => {
                self.close_hover_doc(cx);
                self.close_quick_fix_popup(cx);
                self.close_refactor_popup(cx);
                if self.completion_popup.is_open() {
                    if self.completion_origin == Some((pane, tab)) {
                        self.sync_completion_popup_after_edit(editor, cx);
                    } else {
                        self.close_completion_popup(cx);
                    }
                }
                self.sync_parameter_info_with_caret(editor, cx);
                let buffer = editor.read(cx).shared_buffer();
                let mut dirty_path = None;
                for state in self.panes.values_mut() {
                    for (tab_id, other) in &state.editors {
                        if other.read(cx).shared_buffer().same_document(&buffer) {
                            if other != editor {
                                // Sibling split sharing the buffer: repaint with the new revision.
                                other.update(cx, |_, cx| cx.notify());
                            }
                            if let Some(entry) = state.markdown_previews.get(tab_id) {
                                entry
                                    .preview
                                    .update(cx, MarkdownPreviewView::refresh_if_needed);
                            }
                            dirty_path = dirty_path.or_else(|| {
                                state
                                    .tabs
                                    .tabs()
                                    .iter()
                                    .find(|t| t.id == *tab_id)
                                    .and_then(|t| t.path.clone())
                            });
                        }
                    }
                }
                if let Some(path) = dirty_path {
                    self.sync_dirty_flag(&path);
                }
                self.refresh_analysis(ANALYSIS_DEBOUNCE, cx);
                cx.notify();
            }
            EditorEvent::RunEntryPoint(entry) => {
                let path = self
                    .panes
                    .get(&pane)
                    .and_then(|state| state.tabs.tabs().iter().find(|t| t.id == tab))
                    .and_then(|t| t.path.clone());
                let request = RunEntryPointRequested::from_entry_point(entry, path);
                if request.kind == EntryPointKind::HttpRequest {
                    let text = editor.read(cx).shared_buffer().snapshot().text();
                    self.run_http_request(&request, &text, cx);
                } else if request.kind == EntryPointKind::SqlStatement {
                    let text = editor.read(cx).shared_buffer().snapshot().text();
                    if let Some(path) = request.file_path.as_ref()
                        && let Some(sql) = text.get(entry.byte_range.clone())
                    {
                        self.execute_sql_in_console(path, sql.to_owned(), cx);
                    }
                } else {
                    self.handle_run_request(&request, cx);
                }
                cx.notify();
            }
            EditorEvent::ToggleBreakpoint(row) => {
                let key = self
                    .panes
                    .get(&pane)
                    .and_then(|state| state.tabs.tabs().iter().find(|t| t.id == tab))
                    .and_then(|t| t.path.clone());
                if let Some(key) = key {
                    self.toggle_breakpoint_at(&key, *row, cx);
                }
            }
            EditorEvent::CursorMoved => {
                self.sync_parameter_info_with_caret(editor, cx);
            }
            EditorEvent::Scrolled => {
                self.close_parameter_info(cx);
            }
            EditorEvent::GoToDefinition { row: _, byte } => {
                self.close_hover_doc(cx);
                self.close_parameter_info(cx);
                if !self.dispatch_definition_to_sink(Some(*byte), cx) {
                    self.queued_go_to_definition_byte = Some(*byte);
                    cx.notify();
                }
            }
            EditorEvent::CompletionAutoTrigger { ch, cursor_byte } => {
                self.close_hover_doc(cx);
                self.on_completion_auto_trigger(editor, *ch, *cursor_byte, cx);
            }
            EditorEvent::ContextMenuRequested {
                position,
                row,
                byte,
                ..
            } => {
                self.close_hover_doc(cx);
                self.close_parameter_info(cx);
                self.on_editor_context_menu(pane, tab, *position, *row, *byte, cx);
            }
            EditorEvent::HoverDocRequested { byte, ident_range } => {
                self.trigger_hover_doc_at(pane, tab, *byte, ident_range, cx);
            }
            EditorEvent::HoverPointerLeft => {
                self.on_hover_doc_pointer_left(cx);
            }
            EditorEvent::HoverDismissRequested => {
                self.close_hover_doc(cx);
            }
            EditorEvent::QuickFixRequested { row: _, byte } => {
                self.trigger_quick_fix(Some(*byte), cx);
            }
        }
    }

    /// Activates `pane`/`tab` and opens the editor context menu for a right-click (`KOVA-063`).
    fn on_editor_context_menu(
        &mut self,
        pane: PaneId,
        tab: TabId,
        position: gpui::Point<Pixels>,
        row: usize,
        byte: usize,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(state) = self.panes.get_mut(&pane) {
            state.tabs.select_tab(tab);
        }
        self.set_active_pane(pane, cx);
        self.dock_layout.focus(FocusedRegion::EditorPane(pane));
        self.open_editor_context_menu(position, row, byte, cx);
    }

    /// Handles a gutter `▶` click: `@Test` methods / classes start a *Test Runner* run
    /// (`KOVA-040`); other entry points are logged in the *Run* tab.
    fn handle_run_request(&mut self, request: &RunEntryPointRequested, cx: &mut Context<'_, Self>) {
        if matches!(
            request.kind,
            EntryPointKind::JvmTestMethod
                | EntryPointKind::JvmTestClass
                | EntryPointKind::DartTest
                | EntryPointKind::JsTestSuite
                | EntryPointKind::JsTestCase
        ) {
            let label = test_label(&request.symbol_name);
            let file = match (self.project.root(), &request.file_path) {
                (Some(root), Some(rel)) => Some(root.join(rel)),
                _ => None,
            };
            let test_request = self.test_runner.new_request_in_worktree(
                self.active_worktree_id(),
                label,
                vec![request.symbol_name.clone()],
                self.project.root_owned(),
                file,
            );
            self.start_test_run(test_request, cx);
            return;
        }
        self.bottom_panel
            .append_build_log(request.log_line(), BuildLogKind::Info, None);
        self.dock_layout.bottom_open = Some(DockToolId::Run);
    }

    /// Sends the `.http` request of `request` (`KOVA-042`) and shows the response in the panel
    /// right of the editor area.
    ///
    /// Parsing and `{{var}}` substitution happen here; the network call runs on the
    /// `kova_tools` worker thread, so the UI thread never blocks.
    fn run_http_request(
        &mut self,
        request: &RunEntryPointRequested,
        text: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let file = HttpFile::parse(text);
        let line = request.line;
        let title = file
            .request_at_line(line)
            .map_or_else(|| format!("line {}", line + 1), HttpRequestSpec::summary);
        let panel = self
            .http_panel
            .get_or_insert_with(|| cx.new(HttpResponseView::new))
            .clone();

        let environments = http_env_root(self.project.root(), request.file_path.as_deref())
            .map_or_else(
                || Ok(HttpEnvironments::default()),
                |root| HttpEnvironments::load_from_dir(&root),
            );
        let prepared =
            environments.and_then(|envs| prepare_request_at_line(&file, line, &envs, None));
        let (spec, http_request) = match prepared {
            Ok(ok) => ok,
            Err(err) => {
                panel.update(cx, |view, cx| view.show_error(title, &err, cx));
                return;
            }
        };
        let executor = match self.http_executor.take() {
            Some(executor) => executor,
            None => match HttpExecutor::new(HttpExecutorConfig::default()) {
                Ok(executor) => executor,
                Err(err) => {
                    panel.update(cx, |view, cx| view.show_error(title, &err, cx));
                    return;
                }
            },
        };
        let handle = executor.spawn(http_request);
        self.http_executor = Some(executor);
        panel.update(cx, |view, cx| view.run(spec.summary(), handle, cx));
    }

    /// Returns the `.http` response panel, once a request has been run.
    #[must_use]
    pub const fn http_panel(&self) -> Option<&Entity<HttpResponseView>> {
        self.http_panel.as_ref()
    }

    /// Whether the active tab of the active pane is an `.http` document.
    fn active_tab_is_http(&self) -> bool {
        self.panes
            .get(&self.active_pane)
            .and_then(|pane| pane.tabs.active_tab())
            .and_then(|tab| tab.path.as_deref())
            .is_some_and(|path| detect_language(path) == Some(SyntaxLanguage::Http))
    }

    /// Flushes modified path-backed documents belonging to the workspace via `save_sink` and
    /// returns `(abs_path, text)` snapshots so background build/test runners can write them
    /// atomically before spawning any compiler subprocess.
    fn save_dirty_project_files(&mut self, cx: &mut Context<'_, Self>) -> Vec<(PathBuf, String)> {
        let mut keys: Vec<PathBuf> = self
            .doc_states
            .iter()
            .filter(|(key, doc)| {
                doc.path.is_some()
                    && !self.read_only_docs.contains(*key)
                    && self
                        .documents
                        .get(*key)
                        .is_some_and(|buf| doc.is_dirty(buf.version().as_u64()))
            })
            .map(|(key, _)| key.clone())
            .collect();
        keys.sort();

        let mut snapshots = Vec::with_capacity(keys.len());
        for key in keys {
            if let (Some(disk_path), Some(buffer)) = (
                self.doc_states.get(&key).and_then(|d| d.path.clone()),
                self.documents.get(&key),
            ) {
                snapshots.push((disk_path, buffer.snapshot().text()));
            }
            self.dispatch_save(&key, cx);
        }
        snapshots
    }

    /// Shows `request` in the Test Runner dock and hands it to the host sink.
    fn start_test_run(&mut self, mut request: TestRunRequest, cx: &mut Context<'_, Self>) {
        request.pending_saves = self.save_dirty_project_files(cx);
        self.bottom_panel.clear_build_problems();
        self.last_test_run = Some(LastTestRun {
            label: request.label.clone(),
        });
        let run_id = request.run_id;
        self.test_runner.start(request.clone());
        self.tests_scroll = UniformListScrollHandle::new();
        self.dock_layout.bottom_open = Some(DockToolId::Tests);
        if let Some(sink) = &self.test_sink {
            sink(request);
        } else {
            self.test_runner.apply(
                run_id,
                vec![TestEvent::RunFinished {
                    success: false,
                    message: Some(
                        "No build server attached: open a Gradle/Maven/Cargo project with `kova <dir>`."
                            .to_owned(),
                    ),
                }],
            );
        }
    }

    /// Installs the host executor of test runs (`KOVA-040`).
    pub fn set_test_run_sink(&mut self, sink: TestRunSink) {
        self.test_sink = Some(sink);
    }

    /// Installs the host executor of `Build Project` runs (`KOVA-058`).
    pub fn set_build_sink(&mut self, sink: BuildRunSink) {
        self.build_sink = Some(sink);
    }

    /// Installs the host executor of the default project run (`▶`, `KOVA-083`).
    pub fn set_project_run_sink(&mut self, sink: ProjectRunSink) {
        self.project_run_sink = Some(sink);
    }

    /// Installs the host callback cancelling active build/test runs (`KOVA-058`).
    pub fn set_cancel_run_sink(&mut self, sink: CancelRunSink) {
        self.cancel_run_sink = Some(sink);
    }

    /// Applies a batch of test events reported by the host for `run_id` scoped to `worktree_id`.
    pub fn apply_test_events(
        &mut self,
        worktree_id: Option<&kova_core::WorktreeId>,
        run_id: u64,
        events: Vec<TestEvent>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.matches_active_worktree(worktree_id) {
            if let Some(id) = worktree_id
                && let Some(snapshot) = self.snapshot_for_worktree_mut(id)
            {
                snapshot.test_runner.apply(run_id, events);
            }
            return;
        }
        if self.test_runner.apply(run_id, events) {
            cx.notify();
        }
    }

    /// Applies a batch of streamed build events reported by the host for `run_id` scoped to
    /// `worktree_id`.
    pub fn apply_build_events(
        &mut self,
        worktree_id: Option<&kova_core::WorktreeId>,
        run_id: u64,
        events: Vec<BuildEvent>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.matches_active_worktree(worktree_id) {
            if let Some(id) = worktree_id
                && let Some(snapshot) = self.snapshot_for_worktree_mut(id)
            {
                apply_build_events_to_state(
                    &mut snapshot.active_build_run_id,
                    &mut snapshot.bottom_panel,
                    run_id,
                    events,
                );
            }
            return;
        }
        if apply_build_events_to_state(
            &mut self.active_build_run_id,
            &mut self.bottom_panel,
            run_id,
            events,
        ) {
            self.run_scroll.scroll_to_bottom();
            cx.notify();
        }
    }

    /// Clears previous compiler/build diagnostics while preserving active editor syntax problems.
    pub fn clear_build_problems(
        &mut self,
        worktree_id: Option<&kova_core::WorktreeId>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.matches_active_worktree(worktree_id) {
            if let Some(id) = worktree_id
                && let Some(snapshot) = self.snapshot_for_worktree_mut(id)
            {
                snapshot.bottom_panel.clear_build_problems();
            }
            return;
        }
        self.bottom_panel.clear_build_problems();
        self.clear_build_diagnostics(cx);
        cx.notify();
    }

    /// Replaces the compile diagnostics of `file` reported by the build server.
    pub fn set_build_problems(
        &mut self,
        worktree_id: Option<&kova_core::WorktreeId>,
        file: &str,
        problems: Vec<ProblemEntry>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.matches_active_worktree(worktree_id) {
            if let Some(id) = worktree_id
                && let Some(snapshot) = self.snapshot_for_worktree_mut(id)
            {
                snapshot.bottom_panel.set_build_problems(file, problems);
            }
            return;
        }
        self.bottom_panel.set_build_problems(file, problems.clone());
        self.set_build_diagnostics(file, problems, cx);
        cx.notify();
    }

    /// Starts `Build Project` (`Cmd+F9` / `Ctrl+F9`).
    pub fn build_project_action(&mut self, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root_owned() else {
            self.bottom_panel.start_build("Build Project");
            self.bottom_panel.append_build_log(
                "Open a Gradle, Maven, or Cargo project to build.",
                BuildLogKind::Stderr,
                None,
            );
            self.bottom_panel.finish_build(false, 0);
            self.dock_layout.bottom_open = Some(DockToolId::Run);
            self.set_notice(
                StatusKind::Warning,
                "Open a project folder to build".to_owned(),
                cx,
            );
            return;
        };

        let pending_saves = self.save_dirty_project_files(cx);
        self.bottom_panel.clear_build_problems();

        let build_kind = BuildSystemKind::detect(&root);
        let tool_label = match build_kind {
            BuildSystemKind::Gradle => "Gradle",
            BuildSystemKind::Maven => "Maven",
            BuildSystemKind::Cargo => "Cargo",
            BuildSystemKind::Flutter => "Flutter",
            BuildSystemKind::Dart => "Dart",
            BuildSystemKind::React => "React",
            BuildSystemKind::Node => "Node",
            BuildSystemKind::Mixed => "Gradle / Maven",
            BuildSystemKind::Unknown => self.project.name(),
        };
        let label = format!("Build {tool_label}");

        self.next_build_run_id += 1;
        let run_id = self.next_build_run_id;
        self.active_build_run_id = Some(run_id);
        self.run_panel_shows_project = false;
        self.bottom_panel.start_build(label.clone());
        self.dock_layout.bottom_open = Some(DockToolId::Run);

        let request = BuildRunRequest {
            worktree_id: self.active_worktree_id(),
            run_id,
            label,
            project_root: Some(root),
            env: BTreeMap::new(),
            command: None,
            pending_saves,
        };
        if let Some(sink) = &self.build_sink {
            sink(request);
        } else {
            self.bottom_panel.append_build_log(
                "No build runner attached: launch Kova via `kova <project-dir>`.",
                BuildLogKind::Stderr,
                None,
            );
            self.bottom_panel.finish_build(false, 0);
            self.active_build_run_id = None;
        }
        cx.notify();
    }

    /// Label of the last test run (gutter, run configuration or `Tests ✓`); `▶` never repeats it.
    #[must_use]
    pub fn last_test_run_label(&self) -> Option<&str> {
        self.last_test_run.as_ref().map(|r| r.label.as_str())
    }

    /// Whether the default project run (`▶`) is active.
    #[must_use]
    pub const fn is_project_run_active(&self) -> bool {
        self.active_project_run_id.is_some()
    }

    /// Starts the project's default run (`▶`, `KOVA-083`): Spring Boot / Quarkus / Gradle
    /// `application` / `main` class / `cargo run`, independent of the open editor.
    ///
    /// While a run is active this is a no-op that only highlights the *Run* panel.
    pub fn run_project_action(&mut self, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root_owned() else {
            self.set_notice(
                StatusKind::Warning,
                "Open a Gradle, Maven, or Cargo project to run it".to_owned(),
                cx,
            );
            return;
        };
        self.dock_layout.bottom_open = Some(DockToolId::Run);
        if self.active_project_run_id.is_some() {
            self.run_panel_shows_project = true;
            self.set_notice(
                StatusKind::Info,
                "The project is already running: stop it (■ / ⌘F2) to restart".to_owned(),
                cx,
            );
            cx.notify();
            return;
        }
        let pending_saves = self.save_dirty_project_files(cx);
        // Re-detect the titlebar label on every run (build files may have changed).
        self.project_run_label.borrow_mut().take();
        let label = self.titlebar_run_label();

        self.next_build_run_id += 1;
        let run_id = self.next_build_run_id;
        self.bottom_panel.clear_build_logs();
        self.run_panel_shows_project = true;
        self.run_scroll = ScrollHandle::new();
        let active_wt = self.active_worktree_id();
        let port_config = self.port_config_for_project_run(&root, active_wt.as_ref(), None);
        let request = ProjectRunRequest {
            worktree_id: active_wt,
            run_id,
            project_root: root,
            port_config,
            script: None,
            env: BTreeMap::new(),
            pending_saves,
        };
        if let Some(sink) = &self.project_run_sink {
            self.active_project_run_id = Some(run_id);
            self.project_run_status = Some(ProjectRunStatus::Running { label });
            self.active_port_badge = None;
            sink(request);
        } else {
            self.bottom_panel.append_build_log(
                "No run executor attached: launch Kova via `kova <project-dir>`.",
                BuildLogKind::Stderr,
                None,
            );
            self.project_run_status = Some(ProjectRunStatus::Finished { exit_code: None });
        }
        cx.notify();
    }

    /// Applies a batch of default project run events reported by the host for `run_id` scoped to
    /// `worktree_id`.
    pub fn apply_project_run_events(
        &mut self,
        worktree_id: Option<&kova_core::WorktreeId>,
        run_id: u64,
        events: Vec<RunEvent>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.matches_active_worktree(worktree_id) {
            if let Some(id) = worktree_id
                && let Some(snapshot) = self.snapshot_for_worktree_mut(id)
            {
                apply_project_run_events_to_state(
                    &mut snapshot.active_project_run_id,
                    &mut snapshot.project_run_status,
                    &mut snapshot.bottom_panel,
                    run_id,
                    events,
                );
            }
            return;
        }
        if !apply_project_run_events_to_state(
            &mut self.active_project_run_id,
            &mut self.project_run_status,
            &mut self.bottom_panel,
            run_id,
            events,
        ) {
            return;
        }
        if self.run_panel_shows_project {
            self.run_scroll.scroll_to_bottom();
        }
        self.sync_tab_bar_run_widget();
        cx.notify();
    }

    /// Returns the active worktree's listening-service port badge snapshot (`KOVA-105`), if any.
    #[must_use]
    pub const fn active_port_badge(&self) -> Option<&kova_core::WorktreePortBadge> {
        self.active_port_badge.as_ref()
    }

    /// Returns the presentation model for the active worktree's port badge (`KOVA-105`), if any.
    #[must_use]
    pub fn active_port_badge_view_model(&self) -> Option<PortBadgeViewModel> {
        self.active_port_badge
            .as_ref()
            .map(PortBadgeViewModel::from_badge)
    }

    /// Applies a host-reported port badge update scoped to `worktree_id` and `run_id` (`KOVA-105`).
    pub fn apply_port_badge(
        &mut self,
        worktree_id: Option<&kova_core::WorktreeId>,
        run_id: u64,
        badge: Option<kova_core::WorktreePortBadge>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.matches_active_worktree(worktree_id) {
            if let Some(id) = worktree_id
                && let Some(snapshot) = self.snapshot_for_worktree_mut(id)
                && should_apply_port_badge(
                    snapshot.active_project_run_id,
                    snapshot.active_port_badge.as_ref(),
                    run_id,
                )
            {
                snapshot.active_port_badge = badge;
            }
            return;
        }
        if !should_apply_port_badge(
            self.active_project_run_id,
            self.active_port_badge.as_ref(),
            run_id,
        ) {
            return;
        }
        self.active_port_badge = badge;
        self.status_bar.port_state =
            StatusBarPortState::from_badge(self.active_port_badge.as_ref());
        cx.notify();
    }

    /// Updates the real LSP lifecycle status for `context` (`KOVA-113`).
    ///
    /// If `context` targets an inactive worktree, the update is stored in that worktree's live
    /// snapshot so switching restores it; stale updates for unknown contexts are ignored.
    pub fn set_lsp_status(
        &mut self,
        context: Option<&kova_core::WorktreeContextKey>,
        lsp: LspStatusState,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(ctx) = context
            && self.active_worktree.as_ref() != Some(ctx)
        {
            if let Some(snapshot) = self.worktree_snapshots.get_mut(ctx) {
                snapshot.lsp_status = lsp;
            }
            return;
        }
        self.status_bar.lsp_status = lsp;
        cx.notify();
    }

    /// Atomically applies a full [`StatusBarContextSnapshot`] to the status bar (`KOVA-113`).
    pub fn apply_status_bar_context_snapshot(
        &mut self,
        snapshot: StatusBarContextSnapshot,
        cx: &mut Context<'_, Self>,
    ) {
        self.status_bar.switch_context(snapshot);
        cx.notify();
    }

    /// Updates the current branch (`⌘T` / status bar Pull): fetches remote refs, fast-forwards
    /// the checked-out branch (across ALL repositories in multi-repo workspaces), and refreshes
    /// open editors, Git gutter, Commit panel, and project tree.
    #[allow(
        clippy::too_many_lines,
        reason = "handles both single-repo and parallel multi-repo Cmd+T Update Project workflows"
    )]
    pub fn pull_main_from_status_bar(&mut self, cx: &mut Context<'_, Self>) {
        if matches!(self.status_bar.pull_main_state, PullMainState::Pulling) {
            return;
        }
        let Some(repo) = self.ensure_git_repo_attached(cx) else {
            self.status_bar.pull_main_state = PullMainState::Failed("No Git repository".to_owned());
            self.set_notice(
                StatusKind::Warning,
                "Update Project unavailable: no Git repository".to_owned(),
                cx,
            );
            return;
        };
        let expected_context = self.active_worktree.clone();

        if self.workspace_git_repos.len() >= 2 {
            let repos: Vec<(String, Arc<GitRepository>)> = self
                .workspace_git_repos
                .iter()
                .map(|r| (r.name.clone(), Arc::clone(&r.repo)))
                .collect();
            let repo_count = repos.len();
            self.status_bar.pull_main_state = PullMainState::Pulling;
            self.set_notice(
                StatusKind::Info,
                format!("Updating {repo_count} repositories (⌘T)…"),
                cx,
            );
            cx.notify();

            let job = cx.background_executor().spawn(async move {
                std::thread::scope(|scope| {
                    let handles: Vec<_> = repos
                        .into_iter()
                        .map(|(name, repo)| {
                            scope.spawn(move || (name, repo.update_project_branch()))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect::<Vec<_>>()
                })
            });
            self.pull_main_task = Some(cx.spawn(async move |this, cx| {
                let outcomes = job.await;
                let _ignored = this.update(cx, |shell, cx| {
                    shell.pull_main_task = None;
                    if shell.active_worktree != expected_context {
                        return;
                    }
                    let mut any_changed = false;
                    let mut failures = Vec::new();
                    let mut summaries = Vec::new();
                    for (name, outcome) in outcomes {
                        match outcome {
                            Ok(summary) => {
                                let formatted = Self::format_head_state(&summary.head);
                                if let Some(entry) = shell
                                    .workspace_git_repos
                                    .iter_mut()
                                    .find(|r| r.name == name)
                                {
                                    entry.branch = formatted;
                                }
                                any_changed |= summary.changed;
                                summaries.push(format!("{name}: {}", summary.message));
                            }
                            Err(err) => {
                                let msg = kova_config::redact_sensitive_text(&err.to_string());
                                failures.push(format!("{name}: {msg}"));
                            }
                        }
                    }
                    let preferred_idx = shell.preferred_workspace_repo_index();
                    if let Some(branch_summary) =
                        shell.format_workspace_branch_summary(preferred_idx)
                    {
                        shell.status_bar.git_branch = branch_summary;
                    }
                    shell.refresh_open_editors_git(cx);
                    if let Some((panel, _)) = &shell.commit_panel {
                        panel.update(cx, CommitPanel::refresh);
                    }
                    if any_changed {
                        shell.reload_clean_open_files_from_disk(cx);
                        shell.refresh_worktree_in_background(cx);
                    }
                    if failures.is_empty() {
                        let msg = format!("Updated {repo_count} repos — {}", summaries.join(" · "));
                        shell.status_bar.pull_main_state = PullMainState::Succeeded(msg.clone());
                        shell.set_notice(StatusKind::Info, msg, cx);
                    } else {
                        let msg = failures.join(" · ");
                        shell.status_bar.pull_main_state = PullMainState::Failed(msg.clone());
                        shell.set_notice(StatusKind::Warning, format!("Update failed: {msg}"), cx);
                    }
                    cx.notify();
                });
            }));
            return;
        }

        let branch_label = if self.status_bar.git_branch.is_empty() {
            "current branch".to_owned()
        } else {
            self.status_bar.git_branch.clone()
        };
        self.status_bar.pull_main_state = PullMainState::Pulling;
        self.set_notice(
            StatusKind::Info,
            format!("Updating '{branch_label}' (⌘T)…"),
            cx,
        );
        cx.notify();

        let job = cx
            .background_executor()
            .spawn(async move { repo.update_project_branch() });
        self.pull_main_task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ignored = this.update(cx, |shell, cx| {
                shell.pull_main_task = None;
                if shell.active_worktree != expected_context {
                    return;
                }
                match result {
                    Ok(summary) => {
                        shell.status_bar.git_branch = Self::format_head_state(&summary.head);
                        shell.worktree_bar.set_active_branch(summary.head.label());
                        shell.status_bar.pull_main_state =
                            PullMainState::Succeeded(summary.message.clone());
                        shell.refresh_open_editors_git(cx);
                        if let Some((panel, _)) = &shell.commit_panel {
                            panel.update(cx, CommitPanel::refresh);
                        }
                        if summary.changed {
                            shell.reload_clean_open_files_from_disk(cx);
                            shell.refresh_worktree_in_background(cx);
                        }
                        shell.set_notice(StatusKind::Info, summary.message, cx);
                    }
                    Err(err) => {
                        let msg = kova_config::redact_sensitive_text(&err.to_string());
                        shell.status_bar.pull_main_state = PullMainState::Failed(msg.clone());
                        shell.set_notice(StatusKind::Warning, format!("Update failed: {msg}"), cx);
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Opens `config.toml` (or the active `settings.toml`) from the status bar `config.toml`
    /// action (`KOVA-113`).
    pub fn open_config_toml_from_status_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let path = self
            .status_bar
            .config_toml_path
            .clone()
            .or_else(|| {
                self.settings_source
                    .as_ref()
                    .map(|src| src.settings_path.clone())
            })
            .unwrap_or_else(|| PathBuf::from("config.toml"));
        self.open_config_file(path, window, cx);
    }

    /// Opens the active worktree's confirmed listening service URL in the system browser.
    ///
    /// Strictly a no-op unless a listener is confirmed (`badge.can_open() == true`).
    pub fn open_listening_service_action(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(url) = self
            .active_port_badge
            .as_ref()
            .filter(|badge| badge.can_open())
            .and_then(|badge| badge.open_url.as_deref())
        {
            cx.open_url(url);
        }
    }

    /// Runs all tests in the active project (`Tests ✓`, `Run → Run All Tests`): always every
    /// test of every module, regardless of the open file or the last run.
    pub fn run_all_tests_action(&mut self, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root_owned() else {
            self.set_notice(
                StatusKind::Warning,
                "Open a Gradle, Maven, or Cargo project to run tests".to_owned(),
                cx,
            );
            return;
        };
        let request = self.test_runner.new_request_in_worktree(
            self.active_worktree_id(),
            "All Tests",
            Vec::new(),
            Some(root),
            None,
        );
        self.start_test_run(request, cx);
        cx.notify();
    }

    /// Stops any active build, test run, or debug session (`Cmd+F2` / `Ctrl+F2` / `■`).
    pub fn stop_active_run_action(&mut self, cx: &mut Context<'_, Self>) {
        let mut stopped_any = false;
        let worktree_id = self.active_worktree_id();
        if self.active_project_run_id.is_some() {
            if let Some(cancel) = &self.cancel_run_sink {
                cancel(CancelRunRequest::new(
                    worktree_id.clone(),
                    CancelRunKind::Run,
                ));
            }
            // The host reports `Finished` once the process group exited.
            self.bottom_panel
                .append_build_log("Stopping…", BuildLogKind::Info, None);
            self.dock_layout.bottom_open = Some(DockToolId::Run);
            stopped_any = true;
        }
        if self.debugger.status().is_active() {
            self.send_debug([DebugCommand::Stop]);
            stopped_any = true;
        }
        if matches!(
            self.bottom_panel.build_status(),
            BuildRunStatus::Running { .. }
        ) {
            if let Some(cancel) = &self.cancel_run_sink {
                cancel(CancelRunRequest::new(
                    worktree_id.clone(),
                    CancelRunKind::Build,
                ));
            }
            self.active_build_run_id = None;
            self.bottom_panel.append_build_log(
                "Build stopped by user.",
                BuildLogKind::Stderr,
                None,
            );
            self.bottom_panel.finish_build(false, 0);
            stopped_any = true;
        }
        if self.test_runner.run().is_some_and(TestRun::is_running) {
            if let Some(cancel) = &self.cancel_run_sink {
                cancel(CancelRunRequest::new(worktree_id, CancelRunKind::Test));
            }
            if let Some(run_id) = self.test_runner.request().map(|r| r.run_id) {
                self.test_runner.apply(
                    run_id,
                    vec![TestEvent::RunFinished {
                        success: false,
                        message: Some("Test run stopped by user.".to_owned()),
                    }],
                );
            }
            stopped_any = true;
        }
        if stopped_any {
            cx.notify();
        }
    }

    /// Test Runner state.
    #[must_use]
    pub const fn test_runner(&self) -> &TestRunnerModel {
        &self.test_runner
    }

    /// Run configurations loaded from the project `kova.toml`.
    #[must_use]
    pub fn run_configurations(&self) -> &[RunConfiguration] {
        &self.run_configs
    }

    fn apply_run_configurations(&mut self, loaded: Result<Vec<RunConfiguration>, String>) {
        match loaded {
            Ok(configs) => {
                self.run_configs = configs;
                self.run_configs_error = None;
            }
            Err(err) => self.run_configs_error = Some(err),
        }
        self.sync_tab_bar_run_widget();
    }

    /// Re-reads `kova.toml` off the UI thread.
    fn reload_run_configurations(&mut self, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root_owned() else {
            return;
        };
        let load = cx
            .background_executor()
            .spawn(async move { load_run_configurations(&root) });
        cx.spawn(async move |this, cx| {
            let loaded = load.await;
            this.update(cx, |this, cx| {
                this.apply_run_configurations(loaded);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Writes `config` into `kova.toml` (created on this explicit action only), off the UI
    /// thread, then reloads the list.
    fn save_run_configuration(&mut self, config: RunConfiguration, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root_owned() else {
            self.run_configs_error =
                Some("Open a project directory to save run configurations".to_owned());
            cx.notify();
            return;
        };
        let write = cx.background_executor().spawn(async move {
            let mut doc = ProjectConfigDocument::load_optional(&root)
                .map_err(|e| e.to_string())?
                .unwrap_or_else(ProjectConfigDocument::empty);
            doc.upsert_run_configuration(&config)
                .map_err(|e| e.to_string())?;
            doc.save_to_project(&root).map_err(|e| e.to_string())?;
            Ok::<_, String>(doc.run_configurations().to_vec())
        });
        cx.spawn(async move |this, cx| {
            let result = write.await;
            this.update(cx, |this, cx| {
                this.apply_run_configurations(result);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn active_worktree_is_linked(&self) -> bool {
        self.worktree_bar
            .active_item()
            .is_some_and(|item| !item.is_main_base)
    }

    fn port_config_for_project_run(
        &self,
        root: &Path,
        worktree_id: Option<&kova_core::WorktreeId>,
        script_name: Option<&str>,
    ) -> Option<kova_core::PortOffsetConfig> {
        let wt = worktree_id?;
        let is_node = matches!(
            BuildSystemKind::detect(root),
            BuildSystemKind::React | BuildSystemKind::Node
        );
        if is_node && self.active_worktree_is_linked() {
            let scripts = kova_core::parse_package_json_scripts(root);
            let matched = script_name
                .and_then(|name| scripts.iter().find(|s| s.name == name))
                .or_else(|| {
                    ["dev", "start"]
                        .into_iter()
                        .find_map(|name| scripts.iter().find(|s| s.name == name))
                });
            let is_dev = matched.is_some_and(|s| kova_core::is_dev_server_script(&s.name))
                || script_name.is_some_and(kova_core::is_dev_server_script);
            if is_dev {
                let base_port =
                    kova_core::detect_node_dev_base_port(root, matched.map(|s| s.command.as_str()));
                return Some(
                    kova_core::PortOffsetConfig::for_worktree(wt, Some(base_port))
                        .with_port_env_var("PORT"),
                );
            }
        }
        Some(kova_core::PortOffsetConfig::for_worktree(wt, None))
    }

    /// Starts a Node.js / React `package.json` dev server script via [`ProjectRunRequest`] so it
    /// gets worktree `PORT` offset isolation, `OutputPortMonitor` detection into the Status Bar,
    /// and process-group `Stop` support (`KOVA-128`).
    pub(super) fn run_node_script_as_project_run_in_dir(
        &mut self,
        root: PathBuf,
        label_override: Option<String>,
        script: &str,
        env: BTreeMap<String, String>,
        cx: &mut Context<'_, Self>,
    ) {
        self.dock_layout.bottom_open = Some(DockToolId::Run);
        if self.active_project_run_id.is_some() {
            self.run_panel_shows_project = true;
            self.set_notice(
                StatusKind::Info,
                "The project is already running: stop it (■ / ⌘F2) to restart".to_owned(),
                cx,
            );
            cx.notify();
            return;
        }
        let pending_saves = self.save_dirty_project_files(cx);
        let pm = kova_core::NodePackageManager::detect(&root)
            .unwrap_or(kova_core::NodePackageManager::Npm);
        let label = label_override.unwrap_or_else(|| format!("{} {script}", pm.command_name()));

        self.next_build_run_id += 1;
        let run_id = self.next_build_run_id;
        self.bottom_panel.clear_build_logs();
        self.run_panel_shows_project = true;
        self.run_scroll = ScrollHandle::new();
        let active_wt = self.active_worktree_id();
        let port_config = self.port_config_for_project_run(&root, active_wt.as_ref(), Some(script));
        let request = ProjectRunRequest {
            worktree_id: active_wt,
            run_id,
            project_root: root,
            port_config,
            script: Some(script.to_owned()),
            env,
            pending_saves,
        };
        if let Some(sink) = &self.project_run_sink {
            self.active_project_run_id = Some(run_id);
            self.project_run_status = Some(ProjectRunStatus::Running { label });
            self.active_port_badge = None;
            sink(request);
        } else {
            self.bottom_panel.append_build_log(
                "No run executor attached: launch Kova via `kova <project-dir>`.",
                BuildLogKind::Stderr,
                None,
            );
            self.project_run_status = Some(ProjectRunStatus::Finished { exit_code: None });
        }
        self.sync_tab_bar_run_widget();
        cx.notify();
    }

    /// Runs a `kova.toml` or auto-discovered module / `package.json` run configuration.
    #[allow(
        clippy::too_many_lines,
        reason = "dispatches JUnit, NodeScript, Gradle, Maven, SpringBoot, and Flutter run kinds"
    )]
    fn run_configuration(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        let Some(config) = self.run_configs.get(index).cloned() else {
            return;
        };
        let effective_root = self.project.root_owned().map(|root| {
            config
                .working_dir
                .as_deref()
                .map(str::trim)
                .filter(|wd| !wd.is_empty())
                .map_or_else(|| root.clone(), |wd| root.join(wd))
        });

        if config.kind == RunConfigKind::Junit {
            let targets: Vec<String> = config
                .main_class
                .iter()
                .flat_map(|t| t.split(','))
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .collect();
            let mut request = self.test_runner.new_request_in_worktree(
                self.active_worktree_id(),
                config.name.clone(),
                targets,
                effective_root,
                None,
            );
            request.vm_options.clone_from(&config.vm_options);
            request.env.clone_from(&config.env);
            self.start_test_run(request, cx);
            self.last_run = Some(LastRunTarget::RunConfig(index));
        } else if config.kind == RunConfigKind::NodeScript {
            let script = config
                .task
                .as_deref()
                .unwrap_or(&config.name)
                .trim()
                .to_owned();
            self.last_run = Some(LastRunTarget::RunConfig(index));
            let Some(root) = effective_root else {
                return;
            };
            if kova_core::is_dev_server_script(&script) {
                self.run_node_script_as_project_run_in_dir(
                    root,
                    Some(config.name.clone()),
                    &script,
                    config.env,
                    cx,
                );
                return;
            }
            let command = kova_core::build_tool_command(
                &root,
                kova_core::BuildToolKind::Node,
                &script,
                &kova_core::BuildCommandOptions::default(),
            );
            self.launch_build_command_run(root, config.name, command, config.env, cx);
        } else if matches!(
            config.kind,
            RunConfigKind::GradleTask
                | RunConfigKind::MavenGoal
                | RunConfigKind::SpringBoot
                | RunConfigKind::FlutterRun
        ) {
            self.last_run = Some(LastRunTarget::RunConfig(index));
            let Some(root) = effective_root else {
                return;
            };
            let command = match config.kind {
                RunConfigKind::GradleTask => {
                    let task = config.task.as_deref().unwrap_or("run");
                    kova_core::build_tool_command(
                        &root,
                        kova_core::BuildToolKind::Gradle,
                        task,
                        &kova_core::BuildCommandOptions::default(),
                    )
                }
                RunConfigKind::MavenGoal => {
                    let goal = config.task.as_deref().unwrap_or("spring-boot:run");
                    kova_core::build_tool_command(
                        &root,
                        kova_core::BuildToolKind::Maven,
                        goal,
                        &kova_core::BuildCommandOptions::default(),
                    )
                }
                RunConfigKind::SpringBoot => {
                    let tool = kova_core::detect_build_tool(&root)
                        .unwrap_or(kova_core::BuildToolKind::Gradle);
                    let default_task = if tool == kova_core::BuildToolKind::Maven {
                        "spring-boot:run"
                    } else {
                        "bootRun"
                    };
                    let task = config.task.as_deref().unwrap_or(default_task);
                    kova_core::build_tool_command(
                        &root,
                        tool,
                        task,
                        &kova_core::BuildCommandOptions::default(),
                    )
                }
                RunConfigKind::FlutterRun => {
                    let mut args = vec!["run".to_owned()];
                    args.extend(config.args.iter().cloned());
                    kova_core::BuildToolCommand {
                        program: PathBuf::from("flutter"),
                        args,
                        working_directory: root.clone(),
                    }
                }
                _ => unreachable!(),
            };
            self.launch_build_command_run(root, config.name, command, config.env, cx);
        } else {
            self.last_run = Some(LastRunTarget::RunConfig(index));
            self.bottom_panel.append_build_log(
                format!(
                    "[kova.toml] {} ({}) — unsupported run configuration kind in this build",
                    config.name,
                    config.summary()
                ),
                BuildLogKind::Info,
                None,
            );
        }
        cx.notify();
    }

    fn launch_build_command_run(
        &mut self,
        root: PathBuf,
        label: String,
        command: kova_core::BuildToolCommand,
        env: BTreeMap<String, String>,
        cx: &mut Context<'_, Self>,
    ) {
        self.next_build_run_id = self.next_build_run_id.saturating_add(1);
        let run_id = self.next_build_run_id;
        self.active_build_run_id = Some(run_id);
        self.bottom_panel.clear_build_problems();
        self.bottom_panel.start_build(label.clone());
        self.dock_layout.bottom_open = Some(DockToolId::Run);
        self.run_panel_shows_project = false;
        let pending_saves = self.save_dirty_project_files(cx);
        let request = BuildRunRequest {
            worktree_id: self.active_worktree_id(),
            run_id,
            label,
            project_root: Some(root),
            env,
            command: Some(command),
            pending_saves,
        };
        if let Some(sink) = &self.build_sink {
            sink(request);
        } else {
            self.bottom_panel.append_build_log(
                "No build runner attached",
                BuildLogKind::Stderr,
                None,
            );
            self.bottom_panel.finish_build(false, 0);
            self.active_build_run_id = None;
        }
    }

    fn run_context_action(&mut self, cx: &mut Context<'_, Self>) {
        let Some(editor) = self.active_editor().cloned() else {
            self.set_notice(
                StatusKind::Info,
                "Open a file to run an entry point".to_owned(),
                cx,
            );
            return;
        };
        let path = self.active_document_key();
        let entry = editor.read(cx).debug_entry_point();
        let Some(entry) = entry else {
            self.set_notice(
                StatusKind::Info,
                "Nothing to run here: place the caret in a `main`, `@Test`, or `.http` request"
                    .to_owned(),
                cx,
            );
            return;
        };
        let request = RunEntryPointRequested::from_entry_point(&entry, path);
        if request.kind == EntryPointKind::HttpRequest {
            let text = editor.read(cx).shared_buffer().snapshot().text();
            self.run_http_request(&request, &text, cx);
        } else {
            self.handle_run_request(&request, cx);
        }
        cx.notify();
    }

    /// `▶` / `run.run_last`: the selected `kova.toml` run configuration, otherwise the project's
    /// default run. Never falls back to tests and never depends on the open editor (`KOVA-083`).
    fn run_last_action(&mut self, cx: &mut Context<'_, Self>) {
        match play_target(self.last_run, self.run_configs.len()) {
            Some(idx) => self.run_configuration(idx, cx),
            None => self.run_project_action(cx),
        }
        cx.notify();
    }

    fn handle_test_action(
        &mut self,
        action: &TestRunnerAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.dock_layout.focus(FocusedRegion::BottomPanel);
        if self.test_runner.handle_local(action) {
            cx.notify();
            return;
        }
        match action {
            TestRunnerAction::RerunAll => {
                if let Some(request) = self.test_runner.rerun_all_request() {
                    self.start_test_run(request, cx);
                }
            }
            TestRunnerAction::RerunFailed => {
                if let Some(request) = self.test_runner.rerun_failed_request() {
                    self.start_test_run(request, cx);
                }
            }
            TestRunnerAction::OpenFrame(index) => {
                if let Some(target) = self.test_runner.target_at(*index).cloned() {
                    self.open_path(&target.path, Some((target.line, 1)), window, cx);
                    return;
                }
            }
            TestRunnerAction::SaveConfiguration => {
                if let Some(request) = self.test_runner.request() {
                    let config =
                        RunConfiguration::junit(request.label.clone(), request.targets.join(","));
                    self.save_run_configuration(config, cx);
                }
            }
            TestRunnerAction::ToggleShowPassed
            | TestRunnerAction::ToggleShowFailed
            | TestRunnerAction::SelectRow(_)
            | TestRunnerAction::ToggleRow(_) => {}
        }
        cx.notify();
    }

    fn set_active_pane(&mut self, pane: PaneId, cx: &mut Context<'_, Self>) {
        if !self.panes.contains_key(&pane) {
            return;
        }
        let changed = self.active_pane != pane;
        self.active_pane = pane;
        for (id, state) in &self.panes {
            let is_active = *id == pane;
            for editor in state.editors.values() {
                editor.update(cx, |editor, cx| editor.set_active_pane(is_active, cx));
            }
        }
        if changed {
            self.close_completion_popup(cx);
            self.close_hover_doc(cx);
            self.close_parameter_info(cx);
            self.refresh_analysis(Duration::ZERO, cx);
        }
    }

    pub(crate) fn focus_active_editor(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.dock_layout
            .focus(FocusedRegion::EditorPane(self.active_pane));
        if self.focus_active_git_view(window, cx) {
            cx.notify();
            return;
        }
        if let Some(pane) = self.panes.get(&self.active_pane) {
            if pane.active_markdown_mode() == Some(MarkdownViewMode::Preview)
                && let Some(preview) = pane.active_markdown_preview()
            {
                window.focus(preview.read(cx).focus_handle());
            } else if let Some(editor) = pane.active_editor() {
                window.focus(editor.read(cx).focus_handle());
            } else {
                window.focus(&self.focus_handle);
            }
        } else {
            window.focus(&self.focus_handle);
        }
        cx.notify();
    }

    fn subscribe_markdown_preview(
        preview: &Entity<MarkdownPreviewView>,
        pane: PaneId,
        tab: TabId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Subscription {
        cx.subscribe_in(
            preview,
            window,
            move |this, _preview, event: &MarkdownPreviewEvent, window, cx| match event {
                MarkdownPreviewEvent::Focused => {
                    if let Some(state) = this.panes.get_mut(&pane) {
                        state.tabs.select_tab(tab);
                    }
                    this.set_active_pane(pane, cx);
                    this.dock_layout.focus(FocusedRegion::EditorPane(pane));
                    let is_preview_only = this
                        .panes
                        .get(&pane)
                        .and_then(|state| state.markdown_modes.get(&tab))
                        .is_some_and(|mode| *mode == MarkdownViewMode::Preview);
                    if is_preview_only {
                        window.focus(&this.focus_handle);
                    }
                    cx.notify();
                }
                MarkdownPreviewEvent::OpenRelativePath(target) => {
                    this.open_markdown_relative_link(pane, tab, target, window, cx);
                }
            },
        )
    }

    fn set_markdown_view_mode(
        &mut self,
        pane_id: PaneId,
        tab_id: TabId,
        mode: MarkdownViewMode,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        if !pane.set_markdown_mode(tab_id, mode) {
            return;
        }
        if pane.tabs.active_tab_id() == Some(tab_id) {
            if mode != MarkdownViewMode::Editor
                && let Some(preview) = pane
                    .markdown_previews
                    .get(&tab_id)
                    .map(|entry| entry.preview.clone())
            {
                preview.update(cx, MarkdownPreviewView::refresh_if_needed);
            }
            self.set_active_pane(pane_id, cx);
            self.dock_layout.focus(FocusedRegion::EditorPane(pane_id));
            if let Some(pane) = self.panes.get(&pane_id) {
                if mode == MarkdownViewMode::Preview
                    && let Some(preview) = pane
                        .markdown_previews
                        .get(&tab_id)
                        .map(|entry| &entry.preview)
                {
                    window.focus(preview.read(cx).focus_handle());
                } else if let Some(editor) = pane.editors.get(&tab_id) {
                    window.focus(editor.read(cx).focus_handle());
                }
            }
        }
        cx.notify();
    }

    fn open_markdown_relative_link(
        &mut self,
        pane_id: PaneId,
        tab_id: TabId,
        target: &Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let doc_path = self
            .panes
            .get(&pane_id)
            .and_then(|pane| pane.tabs.tabs().iter().find(|t| t.id == tab_id))
            .and_then(|tab| tab.path.as_deref());
        let Some(resolved) = resolve_markdown_relative_path(doc_path, target) else {
            return;
        };
        self.set_active_pane(pane_id, cx);
        self.open_path(&resolved, None, window, cx);
    }

    pub(crate) fn focus_dock(
        &mut self,
        region: FocusedRegion,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.dock_layout.focus(region);
        if region == FocusedRegion::BottomPanel
            && self.dock_layout.bottom_open == Some(DockToolId::Terminal)
        {
            let dock = self.ensure_terminal(window, cx);
            dock.read(cx).focus_active(window, cx);
        } else if region == FocusedRegion::StructureDock && self.terminal_panel_state.is_open() {
            if let Some(dock) = self.ensure_worktree_terminal(window, cx) {
                dock.read(cx).focus_active(window, cx);
            } else {
                window.focus(&self.focus_handle);
            }
        } else {
            window.focus(&self.focus_handle);
        }
        cx.notify();
    }

    /// Returns the active worktree's right-panel terminal dock, starting its first session on
    /// first use (`KOVA-120`).
    ///
    /// Keyed by the physical worktree root (`self.project.root_owned()`). Switching worktrees or
    /// projects preserves existing sessions in the background and restores them immediately.
    pub(super) fn ensure_worktree_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Entity<TerminalDock>> {
        let root = self.project.root_owned()?;
        if let Some((dock, _)) = self.worktree_terminals.get(&root) {
            return Some(dock.clone());
        }
        let launch = TerminalLaunch::from_settings(Some(root.clone()), &self.applied_settings);
        let initial_maximized = self.terminal_panel_state.is_maximized();
        let dock = cx.new(|cx| {
            let mut dock = TerminalDock::new(launch, cx);
            dock.set_maximized(initial_maximized, cx);
            dock
        });
        let close_root = root.clone();
        let subscription =
            cx.subscribe_in(
                &dock,
                window,
                move |this, _dock, event, window, cx| match event {
                    TerminalDockEvent::AllClosed => {
                        this.close_worktree_terminal(&close_root, window, cx);
                    }
                    TerminalDockEvent::ToggleMaximize => {
                        this.toggle_maximize_right_terminal(window, cx);
                    }
                    TerminalDockEvent::Minimize => {
                        this.minimize_right_terminal(window, cx);
                    }
                    TerminalDockEvent::AttentionChanged => {
                        cx.notify();
                    }
                },
            );
        let owner_project = self
            .active_project_root
            .clone()
            .unwrap_or_else(|| root.clone());
        self.worktree_terminal_owners
            .insert(root.clone(), owner_project);
        self.worktree_terminals
            .insert(root, (dock.clone(), subscription));
        Some(dock)
    }

    /// Counts open terminal tabs requiring user attention inside `worktree_root` (`KOVA-135`).
    pub(super) fn worktree_attention_count(&self, worktree_root: &Path, cx: &gpui::App) -> usize {
        self.worktree_terminals
            .get(worktree_root)
            .map_or(0, |(dock, _)| dock.read(cx).attention_count(cx))
    }

    /// Counts open terminal tabs requiring user attention in the active worktree (`KOVA-134`).
    pub(super) fn active_worktree_attention_count(&self, cx: &gpui::App) -> usize {
        self.project
            .root_owned()
            .as_deref()
            .map_or(0, |root| self.worktree_attention_count(root, cx))
    }

    /// Aggregates terminal attention counts across all worktrees belonging to `project_root`
    /// (`KOVA-136`).
    pub(super) fn project_terminal_attention_count(
        &self,
        project_root: &Path,
        cx: &gpui::App,
    ) -> usize {
        self.worktree_terminals
            .iter()
            .filter(|(wt_root, _)| {
                wt_root.as_path() == project_root
                    || self
                        .worktree_terminal_owners
                        .get(*wt_root)
                        .is_some_and(|owner| owner.as_path() == project_root)
            })
            .map(|(_, (dock, _))| dock.read(cx).attention_count(cx))
            .sum()
    }

    /// Global count of PTY terminal tabs across all open projects/worktrees awaiting user input.
    pub(super) fn total_terminal_attention_count(&self, cx: &gpui::App) -> usize {
        self.worktree_terminals
            .values()
            .map(|(dock, _)| dock.read(cx).attention_count(cx))
            .sum()
    }

    /// Jumps directly to the first PTY terminal tab across all projects/worktrees that needs
    /// user attention (`KOVA-136`, wired into `⌘J`).
    pub(super) fn jump_to_first_terminal_attention(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let target_wt = self
            .worktree_terminals
            .iter()
            .find(|(_, (dock, _))| dock.read(cx).attention_count(cx) > 0)
            .map(|(wt_root, _)| wt_root.clone());
        let Some(wt_root) = target_wt else {
            return false;
        };
        let active_wt = self.project.root_owned();
        if active_wt.as_deref() != Some(wt_root.as_path()) {
            let owner = self
                .worktree_terminal_owners
                .get(&wt_root)
                .cloned()
                .unwrap_or_else(|| wt_root.clone());
            if self.active_project_root.as_deref() != Some(owner.as_path()) {
                self.switch_project_from_rail(owner, window, cx);
            }
            if let Some(item) = self
                .worktree_bar
                .items()
                .iter()
                .find(|item| item.root_path.as_deref() == Some(wt_root.as_path()))
            {
                self.emit_worktree_command(WorktreeHostCommand::SelectWorktree {
                    project_id: item.project_id.clone(),
                    worktree_id: item.worktree_id.clone(),
                });
            }
        }
        if !self.terminal_panel_mode().is_open() {
            self.toggle_right_terminal(window, cx);
        }
        if let Some(dock) = self
            .worktree_terminals
            .get(&wt_root)
            .map(|(dock, _)| dock.clone())
        {
            dock.update(cx, |dock, cx| {
                dock.focus_first_attention_tab(window, cx);
            });
        }
        cx.notify();
        true
    }

    /// Returns the existing right-panel terminal dock for the active worktree, if created.
    pub(super) fn active_worktree_terminal(&self) -> Option<&Entity<TerminalDock>> {
        let root = self.project.root_owned()?;
        self.worktree_terminals.get(&root).map(|(dock, _)| dock)
    }

    /// Hides the right terminal panel after its last tab closed and drops the dock for
    /// `worktree_root` (`KOVA-120`).
    fn close_worktree_terminal(
        &mut self,
        worktree_root: &Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.worktree_terminals.remove(worktree_root);
        self.worktree_terminal_owners.remove(worktree_root);
        if self.project.root_owned().as_deref() == Some(worktree_root) {
            self.minimize_right_terminal(window, cx);
        }
        cx.notify();
    }

    /// Closes and removes the right-panel terminal dock bound to `worktree_root`, if any
    /// (`KOVA-120`).
    ///
    /// Dropping the [`TerminalDock`] terminates its child PTY sessions cleanly so closed or
    /// deleted worktrees never leak background shells.
    pub fn remove_worktree_terminal(
        &mut self,
        worktree_root: &Path,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let removed = self.worktree_terminals.remove(worktree_root).is_some();
        if removed {
            cx.notify();
        }
        removed
    }

    /// Returns the terminal dock, starting its first session on first use (`KOVA-039`).
    ///
    /// The PTY is never started at construction, so cold start and headless tests stay
    /// free of child processes.
    fn ensure_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<TerminalDock> {
        if let Some((dock, _)) = &self.terminal {
            return dock.clone();
        }
        let launch =
            TerminalLaunch::from_settings(self.project.root_owned(), &self.applied_settings);
        let dock = cx.new(|cx| TerminalDock::new(launch, cx));
        let subscription =
            cx.subscribe_in(
                &dock,
                window,
                |this, _dock, event, window, cx| match event {
                    TerminalDockEvent::AllClosed => this.close_terminal(window, cx),
                    TerminalDockEvent::Minimize => {
                        this.dock_layout
                            .toggle_tool(DockToolId::Terminal, this.active_pane);
                        this.focus_active_editor(window, cx);
                        cx.notify();
                    }
                    TerminalDockEvent::ToggleMaximize => {}
                    TerminalDockEvent::AttentionChanged => {
                        cx.notify();
                    }
                },
            );
        self.terminal = Some((dock.clone(), subscription));
        dock
    }

    /// Hides the terminal after its last tab closed and drops the dock.
    fn close_terminal(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.terminal = None;
        if self.dock_layout.bottom_open == Some(DockToolId::Terminal) {
            self.dock_layout
                .toggle_tool(DockToolId::Terminal, self.active_pane);
        }
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    /// Whether keyboard focus is inside any active terminal dock (right worktree panel or bottom
    /// dock).
    fn terminal_focused(
        &self,
        window: &Window,
        cx: &Context<'_, Self>,
    ) -> Option<Entity<TerminalDock>> {
        if self.terminal_panel_state.is_open()
            && let Some(dock) = self
                .active_worktree_terminal()
                .filter(|dock| dock.read(cx).contains_focus(window, cx))
        {
            return Some(dock.clone());
        }
        self.terminal
            .as_ref()
            .map(|(dock, _)| dock)
            .filter(|dock| dock.read(cx).contains_focus(window, cx))
            .cloned()
    }

    fn run_terminal_shortcut(
        &mut self,
        shortcut: TerminalShortcut,
        dock: &Entity<TerminalDock>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let is_right_panel = self
            .active_worktree_terminal()
            .is_some_and(|active| active == dock);
        match shortcut {
            TerminalShortcut::Hide => {
                if is_right_panel {
                    self.minimize_right_terminal(window, cx);
                } else {
                    self.toggle_tool(DockToolId::Terminal, window, cx);
                }
            }
            TerminalShortcut::NewTab => dock.update(cx, |dock, cx| dock.new_tab(window, cx)),
            TerminalShortcut::CloseTab => dock.update(cx, |dock, cx| dock.close_active(window, cx)),
            TerminalShortcut::Clear => {
                dock.update(cx, |dock, cx| dock.update_active(cx, TerminalView::clear));
            }
            TerminalShortcut::Copy => {
                dock.update(cx, |dock, cx| dock.update_active(cx, TerminalView::copy));
            }
            TerminalShortcut::Paste => {
                dock.update(cx, |dock, cx| dock.update_active(cx, TerminalView::paste));
            }
        }
        cx.notify();
    }

    /// Opens `rel_path` in the active pane (or focuses its existing tab) and optionally moves
    /// the cursor to the 1-based `(line, col)`.
    ///
    /// Documents already open in another split reuse the same [`SharedBuffer`]; new files are
    /// read on the background executor so the UI thread never blocks on disk I/O.
    pub fn open_path(
        &mut self,
        rel_path: &Path,
        position: Option<(usize, usize)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.unmaximize_terminal_for_editor(cx);
        if let Some(buffer) = self.documents.get(rel_path).cloned() {
            self.show_document(rel_path, buffer, position, window, cx);
            return;
        }
        let rel = rel_path.to_path_buf();
        let Some(root) = self.project.root_owned() else {
            // Demo project: synthesize a small in-memory document for the selected node.
            let text = format!(
                "// {}\n// Demo project — run `kova <project-dir>` to open a real workspace.\n",
                rel.display()
            );
            let buffer = SharedBuffer::new(Buffer::from_text(&text));
            self.doc_states.insert(
                rel.clone(),
                DocumentState::opened(None, buffer.version().as_u64(), false),
            );
            self.documents.insert(rel.clone(), buffer.clone());
            self.show_document(&rel, buffer, position, window, cx);
            return;
        };
        let abs = root.join(&rel);
        if image_viewer::is_image_preview_path(&abs) {
            self.open_image_tab(&rel, abs, window, cx);
            return;
        }
        let read = cx.background_executor().spawn({
            let abs = abs.clone();
            async move { std::fs::read_to_string(abs) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let text = read.await;
            this.update_in(cx, |this, window, cx| match text {
                Ok(text) => {
                    let buffer = this
                        .documents
                        .entry(rel.clone())
                        .or_insert_with(|| SharedBuffer::new(Buffer::from_text(&text)))
                        .clone();
                    let revision = buffer.version().as_u64();
                    this.doc_states
                        .entry(rel.clone())
                        .or_insert_with(|| DocumentState::opened(Some(abs), revision, false));
                    this.show_document(&rel, buffer, position, window, cx);
                }
                Err(err) => {
                    this.bottom_panel
                        .run_logs
                        .push(format!("Cannot open {}: {err}", rel.display()));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    #[allow(
        clippy::too_many_lines,
        reason = "sequential open-or-focus flow for a document tab"
    )]
    fn show_document(
        &mut self,
        rel_path: &Path,
        buffer: SharedBuffer,
        position: Option<(usize, usize)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.unmaximize_terminal_for_editor(cx);
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_parameter_info(cx);
        self.close_context_menu(cx);
        let pane_id = self.active_pane;
        let doc_key = WorktreeDocumentKey::new(self.active_worktree_id(), rel_path);
        if is_read_only_tree_path(rel_path) {
            self.read_only_docs.insert(rel_path.to_path_buf());
        }
        let existing = self
            .panes
            .get(&pane_id)
            .and_then(|pane| pane.tabs.find_by_document_key(&doc_key))
            .map(|tab| tab.id);
        let tab = if let Some(tab) = existing {
            if let Some(pane) = self.panes.get_mut(&pane_id) {
                pane.tabs.select_tab(tab);
            }
            tab
        } else {
            let vim_enabled = self.vim_enabled;
            let (font_family, font_size) = editor_font(&self.applied_settings);
            let is_read_only = self.read_only_docs.contains(rel_path);
            let lang_hint = SourceLanguageKind::from_path(rel_path);
            let jsx_tags = supports_jsx_tags(rel_path);
            let initial_diagnostics = self.initial_editor_diagnostics(rel_path);
            let editor = cx.new(|cx| {
                let mut editor = EditorView::with_shared_buffer(buffer.clone(), cx);
                editor
                    .set_diagnostics(diagnostics::to_inline_diagnostics(&initial_diagnostics), cx);
                editor.set_highlight_diagnostics(initial_diagnostics, cx);
                editor.set_vim_enabled(vim_enabled, cx);
                editor.set_font(&font_family, font_size, cx);
                editor.set_language_hint(lang_hint);
                editor.set_jsx_tags_enabled(jsx_tags);
                editor.refresh_sql_entry_points();
                editor.set_read_only(is_read_only, cx);
                editor
            });
            if lang_hint == SourceLanguageKind::Sql && !self.query_consoles.contains_key(rel_path) {
                let console_id = QueryConsoleId(self.next_query_console_id);
                self.next_query_console_id = self.next_query_console_id.saturating_add(1);
                let first_src = self
                    .db_explorer
                    .sources()
                    .first()
                    .map(|e| &e.summary.config);
                let mut state = QueryConsoleState::new(
                    console_id,
                    first_src.map(|s| s.id.0.clone()),
                    first_src.map(DataSourceConfig::effective_name),
                    first_src.and_then(|s| s.engine.default_schema().map(str::to_owned)),
                    first_src.map_or(SqlDialect::PostgreSql, |s| s.engine.to_sql_dialect()),
                )
                .with_worktree_id(self.active_worktree_id());
                state.is_attached_file = !rel_path.to_string_lossy().starts_with("kova-console://");
                self.query_consoles.insert(rel_path.to_path_buf(), state);
            }
            let Some(pane) = self.panes.get_mut(&pane_id) else {
                return;
            };
            let tab = pane.tabs.open_or_focus_in_worktree(
                &doc_key,
                file_title(rel_path),
                language_label(rel_path),
                kova_core::EditorTabKind::File,
            );
            pane.tabs.set_read_only(tab, is_read_only);
            pane.editors.insert(tab, editor.clone());
            let subscription = Self::subscribe_editor(&editor, pane_id, tab, cx);
            if let Some(pane) = self.panes.get_mut(&pane_id) {
                pane.subscriptions.insert(tab, subscription);
            }
            if is_markdown_path(rel_path) {
                let preview_id = format!("md-preview-{}-{}", pane_id.0, tab.0);
                let rel_owned = rel_path.to_path_buf();
                let preview =
                    cx.new(|cx| MarkdownPreviewView::new(Some(rel_owned), buffer, preview_id, cx));
                let md_sub = Self::subscribe_markdown_preview(&preview, pane_id, tab, window, cx);
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.markdown_modes.insert(tab, MarkdownViewMode::default());
                    pane.markdown_previews.insert(
                        tab,
                        MarkdownPreviewEntry {
                            preview,
                            _subscription: md_sub,
                        },
                    );
                }
            }
            tab
        };

        if let Some(editor) = self
            .panes
            .get(&pane_id)
            .and_then(|pane| pane.editors.get(&tab))
            .cloned()
        {
            let is_read_only = self.read_only_docs.contains(rel_path);
            let lang_hint = SourceLanguageKind::from_path(rel_path);
            let jsx_tags = supports_jsx_tags(rel_path);
            if let Some(pane) = self.panes.get_mut(&pane_id) {
                pane.tabs.set_read_only(tab, is_read_only);
            }
            self.attach_editor_git(rel_path, &editor, cx);
            editor.update(cx, |editor, cx| {
                editor.set_language_hint(lang_hint);
                editor.set_jsx_tags_enabled(jsx_tags);
                editor.set_read_only(is_read_only, cx);
                if let Some((line, col)) = position {
                    editor.go_to_line_column(line, Some(col), cx);
                    editor.force_vim_normal(cx);
                }
            });
            let preview_focus = self
                .panes
                .get(&pane_id)
                .filter(|pane| pane.markdown_modes.get(&tab) == Some(&MarkdownViewMode::Preview))
                .and_then(|pane| pane.markdown_previews.get(&tab))
                .map(|entry| entry.preview.clone());
            if let Some(preview) = preview_focus {
                window.focus(preview.read(cx).focus_handle());
            } else {
                window.focus(editor.read(cx).focus_handle());
            }
        }
        self.refresh_debug_gutters(cx);
        self.record_recent_file(rel_path);
        if self.always_select_opened_file && self.project_tree.reveal_path(rel_path) {
            self.project_scroll
                .scroll_to_item(self.project_tree.selected_index(), ScrollStrategy::Center);
        }
        self.set_active_pane(pane_id, cx);
        self.dock_layout.focus(FocusedRegion::EditorPane(pane_id));
        self.refresh_analysis(Duration::ZERO, cx);
        self.emit_save_session(cx);
        cx.notify();
    }

    fn record_recent_file(&mut self, rel_path: &Path) {
        self.recent_files.retain(|p| p != rel_path);
        self.recent_files.insert(0, rel_path.to_path_buf());
        if self.recent_files.len() > 64 {
            self.recent_files.truncate(64);
        }
    }

    fn select_tab(
        &mut self,
        pane: PaneId,
        tab: TabId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_parameter_info(cx);
        self.close_context_menu(cx);
        let (path, db_query_id) = if let Some(state) = self.panes.get_mut(&pane) {
            state.tabs.select_tab(tab);
            (
                state.tabs.active_tab().and_then(|t| t.path.clone()),
                state.db_result_tabs.get(&tab).copied(),
            )
        } else {
            (None, None)
        };
        if let Some(qid) = db_query_id {
            self.db_results.select_tab(qid);
        } else if let Some(path) = path {
            self.record_recent_file(&path);
            if self.always_select_opened_file && self.project_tree.reveal_path(&path) {
                self.project_scroll
                    .scroll_to_item(self.project_tree.selected_index(), ScrollStrategy::Center);
            }
        }
        self.set_active_pane(pane, cx);
        self.sync_tab_bar_run_widget();
        self.refresh_analysis(Duration::ZERO, cx);
        self.emit_save_session(cx);
        self.focus_active_editor(window, cx);
    }

    fn close_tab(
        &mut self,
        pane: PaneId,
        tab: TabId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_context_menu(cx);
        let Some(state) = self.panes.get_mut(&pane) else {
            return;
        };
        let closed_db_query = state.db_result_tabs.get(&tab).copied();
        state.remove_tab_state(tab);
        let now_empty = state.tabs.tab_count() == 0;
        if let Some(qid) = closed_db_query {
            self.db_results.close_tab(qid);
        }

        if now_empty && self.split_tree.close(pane) {
            self.panes.remove(&pane);
            let next = self.split_tree.first_pane();
            self.set_active_pane(next, cx);
        } else {
            self.set_active_pane(pane, cx);
        }
        self.drop_unused_documents();
        self.sync_tab_bar_run_widget();
        self.refresh_analysis(Duration::ZERO, cx);
        self.emit_save_session(cx);
        self.focus_active_editor(window, cx);
    }

    fn drop_unused_documents(&mut self) {
        let panes = &self.panes;
        self.documents.retain(|path, _| {
            panes
                .values()
                .any(|pane| pane.tabs.find_by_path(path).is_some())
        });
        let documents = &self.documents;
        self.doc_states
            .retain(|path, _| documents.contains_key(path));
        self.read_only_docs
            .retain(|path| documents.contains_key(path));
        self.query_consoles
            .retain(|path, _| documents.contains_key(path));
        self.document_modes
            .retain(|path, _| documents.contains_key(path));
        self.prune_document_diagnostics();
    }

    // ---------------------------------------------------------------------------------------
    // Document persistence: CLI open, `Cmd+S` / `Ctrl+S` saves, status notices (`KOVA-016`)
    // ---------------------------------------------------------------------------------------

    /// Installs the callback that persists [`crate::SaveRequest`]s off the UI thread.
    pub fn set_save_sink(&mut self, sink: SaveSink) {
        self.save_sink = Some(sink);
    }

    /// Returns the persistence state of the document shown in the active tab.
    #[must_use]
    pub fn active_document_state(&self) -> Option<&DocumentState> {
        let key = self.active_document_key()?;
        self.doc_states.get(&key)
    }

    /// Returns `true` when the document in the active tab has unsaved changes.
    #[must_use]
    pub fn is_active_document_dirty(&self) -> bool {
        self.active_document_key()
            .is_some_and(|key| self.is_document_dirty(&key))
    }

    fn active_document_key(&self) -> Option<PathBuf> {
        self.panes
            .get(&self.active_pane)?
            .tabs
            .active_tab()?
            .path
            .clone()
    }

    fn is_document_dirty(&self, key: &Path) -> bool {
        match (self.doc_states.get(key), self.documents.get(key)) {
            (Some(doc), Some(buffer)) => doc.is_dirty(buffer.version().as_u64()),
            _ => false,
        }
    }

    /// Recomputes the tab dirty marker of `key` in every pane from its saved revision.
    fn sync_dirty_flag(&mut self, key: &Path) {
        if key.to_string_lossy().starts_with("kova-console://") || is_git_view_key(key) {
            return;
        }
        let dirty = match (self.doc_states.get(key), self.documents.get(key)) {
            (Some(doc), Some(buffer)) => doc.is_dirty(buffer.version().as_u64()),
            _ => true,
        };
        for state in self.panes.values_mut() {
            if let Some(id) = state.tabs.find_by_path(key).map(|t| t.id) {
                state.tabs.set_dirty(id, dirty);
            }
        }
    }

    /// Shows a document passed on the command line: loaded from disk (`buffer = Some`) or a
    /// new, not yet existing file (`buffer = None`) at `path`, then jumps to the optional
    /// 1-based `line` / `column` with the line centered in the viewport.
    pub fn open_document(
        &mut self,
        path: PathBuf,
        buffer: Option<Buffer>,
        line: Option<usize>,
        column: Option<usize>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let key = project::document_key(self.project.root(), &path);
        self.discover_git_for_path(&path, cx);
        let shared = if let Some(existing) = self.documents.get(&key) {
            existing.clone()
        } else {
            let is_new_file = buffer.is_none();
            let shared = SharedBuffer::new(buffer.unwrap_or_default());
            self.doc_states.insert(
                key.clone(),
                DocumentState::opened(Some(path), shared.version().as_u64(), is_new_file),
            );
            self.documents.insert(key.clone(), shared.clone());
            shared
        };
        self.show_document(&key, shared, None, window, cx);
        if let Some(line) = line
            && let Some(editor) = self.active_editor().cloned()
        {
            editor.update(cx, |editor, cx| editor.go_to_line_column(line, column, cx));
        }
        cx.notify();
    }

    /// Reports a document that could not be opened (directory, non-UTF-8, I/O error); no tab
    /// is created, so the unreadable file can never be overwritten by an accidental save.
    pub fn report_open_error(&mut self, message: String, cx: &mut Context<'_, Self>) {
        self.bottom_panel.run_logs.push(message.clone());
        self.doc_notice = Some((StatusKind::Error, message));
        cx.notify();
    }

    /// Shows a configuration notice in the status bar (e.g. an invalid `settings.toml`).
    pub fn set_notice(&mut self, kind: StatusKind, message: String, cx: &mut Context<'_, Self>) {
        self.config_notice = Some((kind, message));
        cx.notify();
    }

    /// Clears the configuration notice set by [`Self::set_notice`].
    pub fn clear_notice(&mut self, cx: &mut Context<'_, Self>) {
        if self.config_notice.take().is_some() {
            cx.notify();
        }
    }

    /// Applies the result of a background save started by `Cmd+S` / `Ctrl+S`.
    ///
    /// The ticket identifies the document that issued the save, whichever tab is active now;
    /// results for documents closed in the meantime are ignored.
    pub fn finish_save(
        &mut self,
        ticket: SaveTicket,
        result: Result<(), String>,
        cx: &mut Context<'_, Self>,
    ) {
        self.finish_save_inner(ticket, result, None, None, cx);
    }

    /// Window-aware variant of [`Self::finish_save`] that also restores editor focus when a
    /// pending *Save & Switch* completes (`KOVA-054`).
    pub fn finish_save_with_window(
        &mut self,
        ticket: SaveTicket,
        result: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.finish_save_inner(ticket, result, None, Some(window), cx);
    }

    /// Window-aware variant of [`Self::finish_save`] that also synchronizes formatted text
    /// produced by Format on Save (`KOVA-129`) back into the open buffer when the buffer was not
    /// modified while the save was in flight.
    pub fn finish_save_formatted_with_window(
        &mut self,
        ticket: SaveTicket,
        result: Result<(), String>,
        formatted_text: Option<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.finish_save_inner(ticket, result, formatted_text, Some(window), cx);
    }

    fn finish_save_inner(
        &mut self,
        ticket: SaveTicket,
        result: Result<(), String>,
        formatted_text: Option<String>,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(key) = self
            .doc_states
            .iter()
            .find(|(_, doc)| doc.generation() == ticket.generation)
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        let saved = result.is_ok();
        let error_message = result.as_ref().err().cloned();
        let resave = self
            .doc_states
            .get_mut(&key)
            .is_some_and(|doc| doc.finish_save(ticket, result));
        if saved
            && !resave
            && let Some(formatted) = formatted_text
            && let Some(buffer) = self.documents.get(&key).cloned()
            && buffer.version().as_u64() == ticket.revision
        {
            let len = buffer.snapshot().len_bytes();
            if let Ok(new_version) = buffer.apply_edit(0..len, &formatted) {
                if let Some(doc) = self.doc_states.get_mut(&key) {
                    doc.mark_saved_revision(new_version.as_u64());
                }
                for state in self.panes.values() {
                    for editor in state.editors.values() {
                        if editor.read(cx).shared_buffer().same_document(&buffer) {
                            editor.update(cx, |_, cx| cx.notify());
                        }
                    }
                }
            }
        }
        if resave {
            // Edits happened while the previous save ran and another save was requested.
            self.dispatch_save(&key, cx);
        }
        self.sync_dirty_flag(&key);
        if saved {
            self.on_git_file_saved(cx);
            if !resave
                && let Some(root) = self.project.root()
                && key.starts_with(root)
                && BuildSystemKind::detect(root) == BuildSystemKind::Flutter
                && self.active_project_run_id.is_some()
                && let Some(cancel) = &self.cancel_run_sink
            {
                cancel(CancelRunRequest::new(
                    self.active_worktree_id(),
                    CancelRunKind::HotReload,
                ));
            }
        }
        if saved && key.file_name().is_some_and(|n| n == "kova.toml") {
            self.reload_run_configurations(cx);
        }
        if self.close_after_save.as_deref() == Some(key.as_path()) && !resave {
            self.close_after_save = None;
            if saved {
                self.close_document_tabs(&key, cx);
            }
        }
        self.handle_pending_switch_save_finished(
            &key,
            ticket,
            error_message.as_deref().map_or(Ok(()), Err),
            resave,
            window,
            cx,
        );
        cx.notify();
    }

    /// Closes every tab showing `key` (the `:wq` close that waits for the save to succeed).
    fn close_document_tabs(&mut self, key: &Path, cx: &mut Context<'_, Self>) {
        let tabs: Vec<(PaneId, TabId)> = self
            .panes
            .iter()
            .filter_map(|(pane, state)| state.tabs.find_by_path(key).map(|tab| (*pane, tab.id)))
            .collect();
        for (pane, tab) in tabs {
            self.detach_tab(pane, tab);
        }
        if !self.split_tree.contains(self.active_pane) {
            let first = self.split_tree.first_pane();
            self.set_active_pane(first, cx);
        }
        self.dock_layout
            .focus(FocusedRegion::EditorPane(self.active_pane));
        self.drop_unused_documents();
        self.sync_tab_bar_run_widget();
        self.refresh_analysis(Duration::ZERO, cx);
    }

    fn save_action(&mut self, _: &Save, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.save_active(window, cx);
    }

    /// Saves the active document (`Cmd+S`, `:w`), asking for a path when it has none.
    fn save_active(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(key) = self.active_document_key() else {
            return;
        };
        if is_git_view_key(&key) {
            return;
        }
        if self.read_only_docs.contains(&key) {
            self.doc_notice = Some((StatusKind::Warning, "Document is read-only".to_owned()));
            cx.notify();
            return;
        }
        let has_path = self
            .doc_states
            .get(&key)
            .is_some_and(|doc| doc.path.is_some());
        if has_path {
            self.dispatch_save(&key, cx);
        } else {
            Self::prompt_save_path(key, window, cx);
        }
    }

    /// Hands the current snapshot of `key` to the save sink without touching the disk.
    fn dispatch_save(&mut self, key: &Path, cx: &mut Context<'_, Self>) {
        let Some(snapshot) = self.documents.get(key).map(SharedBuffer::snapshot) else {
            return;
        };
        let Some(doc) = self.doc_states.get_mut(key) else {
            return;
        };
        let project_root = self.project.root_owned();
        let format_on_save = self.applied_settings.editor.format_on_save;
        match doc.begin_save(snapshot) {
            SaveAction::Dispatch(mut request) => {
                request.project_root = project_root;
                request.format_on_save = format_on_save;
                if let Some(sink) = &self.save_sink {
                    sink(request);
                } else {
                    doc.finish_save(request.ticket, Err("Saving is not available".to_owned()));
                }
                self.doc_notice = None;
            }
            SaveAction::Queued => {}
            SaveAction::NeedsPath => {
                self.doc_notice =
                    Some((StatusKind::Warning, SAVE_PATH_REQUIRED_MESSAGE.to_owned()));
            }
        }
        cx.notify();
    }

    /// Asks for a target path for a document without a file (welcome / demo buffer) via the
    /// native *Save As* dialog, falling back to a status-bar hint when the platform cannot
    /// show one.
    fn prompt_save_path(key: PathBuf, window: &mut Window, cx: &mut Context<'_, Self>) {
        let directory = std::env::current_dir().unwrap_or_default();
        let suggested = key.file_name().map_or_else(
            || "Untitled.java".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        let receiver = cx.prompt_for_new_path(&directory, Some(&suggested));
        cx.spawn_in(window, async move |this, cx| {
            let chosen = receiver.await;
            drop(this.update(cx, |shell, cx| match chosen {
                Ok(Ok(Some(path))) => {
                    if let Some(doc) = shell.doc_states.get_mut(&key) {
                        doc.set_path(path);
                    }
                    shell.dispatch_save(&key, cx);
                }
                Ok(Ok(None)) => {}
                _ => {
                    shell.doc_notice =
                        Some((StatusKind::Warning, SAVE_PATH_REQUIRED_MESSAGE.to_owned()));
                    cx.notify();
                }
            }));
        })
        .detach();
    }

    /// Window title for the active tab: `Main.java • — Kova` when dirty.
    fn active_window_title(&self) -> String {
        let Some(tab) = self
            .panes
            .get(&self.active_pane)
            .and_then(|pane| pane.tabs.active_tab())
        else {
            return "Kova".to_owned();
        };
        let dirty = tab
            .path
            .as_deref()
            .is_some_and(|key| self.is_document_dirty(key));
        if dirty {
            format!("{} • — Kova", tab.title)
        } else {
            format!("{} — Kova", tab.title)
        }
    }

    /// Status-bar text for the active document: a pending notice, else its save status.
    fn document_status(&self) -> (StatusKind, String) {
        self.doc_notice.clone().unwrap_or_else(|| {
            self.active_document_state()
                .map_or((StatusKind::Info, "Ready".to_owned()), |doc| {
                    doc.status_label()
                })
        })
    }

    /// Splits the active pane along `axis`; the new pane shows the same document through the
    /// shared buffer (independent scroll offset and cursor) and becomes active.
    pub fn split_active_pane(
        &mut self,
        axis: SplitAxis,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let source = self.active_pane;
        let new_id = PaneId(self.split_tree.max_pane_id() + 1);
        if !self.split_tree.split_pane(source, axis, new_id) {
            return;
        }
        self.panes.insert(new_id, PaneState::new(new_id));
        let active_doc = self
            .panes
            .get(&source)
            .and_then(|pane| pane.tabs.active_tab())
            .and_then(|tab| tab.path.clone())
            .and_then(|path| self.documents.get(&path).cloned().map(|buf| (path, buf)));
        self.active_pane = new_id;
        if let Some((path, buffer)) = active_doc {
            self.show_document(&path, buffer, None, window, cx);
        } else {
            self.set_active_pane(new_id, cx);
            cx.notify();
        }
    }

    fn toggle_tool(&mut self, tool: DockToolId, window: &mut Window, cx: &mut Context<'_, Self>) {
        if tool == DockToolId::Terminal {
            self.toggle_right_terminal(window, cx);
            return;
        }
        if tool == DockToolId::BuildTools {
            self.toggle_build_tools_left_dock(window, cx);
            return;
        }
        // An explicit tool window request leaves Focus Mode deterministically (FR-1.2).
        let was_db_studio = self.is_database_studio_active();
        if tool == DockToolId::Database && !was_db_studio {
            self.on_enter_database_studio();
        }
        self.focus_tiling.exit_for_explicit_tool();
        self.dock_layout.toggle_tool(tool, self.active_pane);
        let now_db_studio = self.is_database_studio_active();
        if was_db_studio && !now_db_studio {
            self.on_leave_database_studio(window, cx);
        }
        if tool == DockToolId::Commit {
            self.refresh_commit_dock(window, cx);
        }
        self.emit_save_session(cx);
        match self.dock_layout.focused {
            FocusedRegion::EditorPane(_) => self.focus_active_editor(window, cx),
            region => self.focus_dock(region, window, cx),
        }
    }

    fn show_bottom_tab(&mut self, tab: BottomTab, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.dock_layout.bottom_open != Some(tab.tool()) {
            self.dock_layout.toggle_tool(tab.tool(), self.active_pane);
        }
        self.emit_save_session(cx);
        self.focus_dock(FocusedRegion::BottomPanel, window, cx);
    }

    fn jump_to_symbol(&mut self, index: usize, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.structure.select_index(index);
        let Some((line, col)) = self.structure.selected_item().map(|s| (s.line, s.col)) else {
            return;
        };
        if let Some(editor) = self.active_editor().cloned() {
            editor.update(cx, |editor, cx| editor.set_cursor_position(line, col, cx));
        }
        self.focus_active_editor(window, cx);
    }

    fn jump_to_problem(&mut self, index: usize, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.bottom_panel.select_problem(index);
        let Some(problem) = self.bottom_panel.selected_problem().cloned() else {
            return;
        };
        self.open_path(
            Path::new(&problem.file),
            Some((problem.line, problem.col)),
            window,
            cx,
        );
    }

    // ---------------------------------------------------------------------------------------
    // Keyboard and mouse handling
    // ---------------------------------------------------------------------------------------

    /// Returns whether the *Search Everywhere* modal overlay is open.
    #[must_use]
    pub const fn is_search_everywhere_open(&self) -> bool {
        self.search_everywhere.is_open()
    }

    /// Returns the headless *Search Everywhere* state for inspection and testing.
    #[must_use]
    pub const fn search_everywhere_state(&self) -> &SearchEverywhereState {
        self.search_everywhere.state()
    }

    /// Returns whether the *Find in Files* modal overlay is open.
    #[must_use]
    pub const fn is_find_in_files_open(&self) -> bool {
        self.find_in_files.is_open()
    }

    /// Returns the headless *Find in Files* state for inspection and testing.
    #[must_use]
    pub const fn find_in_files_state(&self) -> &FindInFilesState {
        self.find_in_files.state()
    }

    /// Computes the active focused editor (when focused) and the corresponding [`DispatchContext`].
    fn active_editor_and_dispatch_context(
        &self,
        window: &Window,
        cx: &Context<'_, Self>,
    ) -> (Option<Entity<EditorView>>, DispatchContext) {
        let editor = self
            .active_editor()
            .filter(|editor| editor.read(cx).focus_handle().is_focused(window))
            .cloned();
        let vim_status = editor.as_ref().and_then(|e| e.read(cx).vim_status());
        let leaf = match (&editor, &vim_status) {
            (Some(_), Some(status)) => status.focus,
            (Some(_), None) => kova_core::FocusContext::EditorText,
            (None, _) if self.terminal_focused(window, cx).is_some() => {
                kova_core::FocusContext::Terminal
            }
            (None, _) => match self.dock_layout.focused {
                FocusedRegion::ProjectDock => {
                    if self.dock_layout.left_open == Some(DockToolId::Database) {
                        kova_core::FocusContext::ToolWindow
                    } else {
                        kova_core::FocusContext::ProjectTree
                    }
                }
                FocusedRegion::StructureDock => kova_core::FocusContext::StructureView,
                FocusedRegion::BottomPanel => kova_core::FocusContext::ToolWindow,
                FocusedRegion::EditorPane(_) => kova_core::FocusContext::Workspace,
            },
        };
        let editor_read_only = editor.as_ref().is_some_and(|e| e.read(cx).is_read_only());
        let sql_console_active = editor.as_ref().is_some_and(|e| {
            e.read(cx).language_hint() == SourceLanguageKind::Sql
                || self
                    .active_document_key()
                    .is_some_and(|path| self.query_consoles.contains_key(&path))
        });
        (
            editor,
            DispatchContext {
                leaf,
                vim_enabled: self.vim_enabled,
                editor_read_only,
                sql_console_active,
                diff_viewer_active: self.git_view_active(),
            },
        )
    }

    /// Handles modifier-only events (macOS `NSFlagsChanged` / X11 modifier edges) to detect
    /// clean `Shift+Shift` double-taps across every island and Vim mode (`KOVA-050`) and to
    /// update `Cmd+Hover` / `Ctrl+Hover` link underlines in visible editors (`KOVA-051`).
    fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let modal_open = self.settings_open
            || self.commit_panel_open
            || self.branches_popup_open
            || self.open_project_modal.is_some()
            || self.add_source_modal.is_some()
            || self.new_item_modal.is_open()
            || self.find_in_files.is_open()
            || self.ex_line.is_some()
            || self.debugger.evaluate_modal().is_some()
            || self.agent_handoff_modal.is_open()
            || self.query_history_overlay.is_open();
        let held = if modal_open || self.search_everywhere.is_open() {
            false
        } else {
            is_go_to_def_modifiers(event.modifiers, cfg!(target_os = "macos"))
        };
        if HoverPopupState::should_dismiss_for_modifiers(held) {
            self.close_hover_doc(cx);
        }
        for pane in self.panes.values() {
            if let Some(editor) = pane.active_editor() {
                editor.update(cx, |editor, cx| {
                    editor.set_go_to_def_modifier_held(held, cx);
                });
            }
        }

        if modal_open {
            self.keymap
                .sync_modifiers_and_cancel(event.modifiers, event.capslock.on);
            return;
        }
        let ctx = if self.search_everywhere.is_open() {
            DispatchContext {
                leaf: kova_core::FocusContext::SearchEverywhere,
                vim_enabled: self.vim_enabled,
                editor_read_only: false,
                sql_console_active: false,
                diff_viewer_active: false,
            }
        } else {
            self.active_editor_and_dispatch_context(window, cx).1
        };
        if let DispatchOutcome::Action(action) = self.keymap.dispatch_modifiers_changed(
            event.modifiers,
            event.capslock.on,
            ctx,
            Instant::now(),
        ) {
            self.chord_hint = None;
            self.run_shell_action(action, window, cx);
            cx.notify();
        }
    }

    /// Capture-phase key router (`KOVA-026` FR-3): runs before the editor sees the key, in the
    /// order `Ex line → chord continuation → Vim → IME guard → JetBrains keymap`
    /// ([`key_route`]). Keys nobody claims propagate to the editor and the IME unchanged.
    fn handle_key_capture(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.keymap.cancel_modifier_tap();
        let keystroke = &event.keystroke;
        if self.handle_overlay_key_capture(keystroke, window, cx) {
            return;
        }
        let (editor, ctx) = self.active_editor_and_dispatch_context(window, cx);
        let (vim_status, vim_owns_keys) = editor.as_ref().map_or((None, false), |editor| {
            let editor = editor.read(cx);
            (editor.vim_status(), editor.vim_owns_keys())
        });
        let accepts_text = editor.is_some() && !vim_owns_keys;
        let flags = RouteFlags {
            command_line_open: false,
            chord_pending: self.keymap.has_pending(),
            vim_owns_keys,
            text_composition: accepts_text
                && is_text_composition(keystroke, self.keymap.platform()),
        };

        match key_route(flags) {
            KeyRoute::TextInput | KeyRoute::CommandLine => {}
            KeyRoute::VimThenKeymap => {
                if let (Some(editor), Some(stroke)) = (&editor, vim_stroke(keystroke)) {
                    let result =
                        editor.update(cx, |editor, cx| editor.handle_vim_key(stroke, window, cx));
                    match result {
                        VimKeyResult::Handled { .. } => {
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        VimKeyResult::OpenCommandLine(prefix) => {
                            self.ex_line = Some(ExCommandLine::new(prefix));
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        VimKeyResult::GoToDefinition => {
                            self.go_to_definition_at(None, window, cx);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        VimKeyResult::PassThrough => {}
                    }
                }
                self.dispatch_keymap(keystroke, ctx, window, cx);
            }
            KeyRoute::ChordContinuation | KeyRoute::Keymap => {
                // Vim INSERT: keys that leave the mode go to Vim before the keymap.
                if !flags.chord_pending
                    && let Some(editor) = &editor
                    && vim_status.is_some()
                    && is_vim_insert_exit(keystroke)
                    && let Some(stroke) = vim_stroke(keystroke)
                {
                    editor.update(cx, |editor, cx| editor.handle_vim_key(stroke, window, cx));
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                self.dispatch_keymap(keystroke, ctx, window, cx);
            }
        }
    }

    fn handle_overlay_key_capture(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.handle_agent_handoff_key(keystroke, cx) {
            cx.stop_propagation();
            return true;
        }
        if self.handle_project_dropdown_key(keystroke, window, cx) {
            return true;
        }
        if self.handle_new_task_modal_key(keystroke, window, cx) {
            return true;
        }
        if self.handle_blocked_queue_key(keystroke, window, cx) {
            return true;
        }
        if self.handle_finish_menu_key(keystroke, window, cx) {
            return true;
        }
        if self.handle_git_prompt_key(keystroke, window, cx) {
            return true;
        }
        if self.handle_context_menu_key(keystroke, window, cx) {
            return true;
        }
        if self.settings_open {
            self.handle_settings_key(keystroke, window, cx);
            cx.stop_propagation();
            return true;
        }
        if self.handle_open_project_modal_key(keystroke, window, cx) {
            cx.stop_propagation();
            return true;
        }
        if self.handle_add_source_modal_key(keystroke, window, cx) {
            cx.stop_propagation();
            return true;
        }
        if self.handle_update_modal_key(keystroke, window, cx) {
            cx.stop_propagation();
            return true;
        }
        if self.handle_new_item_modal_key(keystroke, window, cx) {
            cx.stop_propagation();
            return true;
        }
        if self.handle_commit_panel_key(keystroke, window, cx) {
            return true;
        }
        if self.handle_branches_popup_key(keystroke, window, cx) {
            return true;
        }
        // *Evaluate Expression* (`Alt+F8`) owns every key while open (`KOVA-041`).
        if self.handle_evaluate_key(keystroke, cx) {
            cx.stop_propagation();
            return true;
        }
        if self.handle_query_history_overlay_key(keystroke, window, cx) {
            cx.stop_propagation();
            return true;
        }
        if self.ex_line.is_some() {
            self.handle_ex_key(keystroke, window, cx);
            cx.stop_propagation();
            return true;
        }
        if self.search_everywhere.is_open() {
            self.handle_search_everywhere_key(keystroke, window, cx);
            cx.stop_propagation();
            return true;
        }
        if self.find_in_files.is_open() {
            self.handle_find_in_files_key(keystroke, window, cx);
            cx.stop_propagation();
            return true;
        }
        if self.handle_find_bar_capture(keystroke, window, cx) {
            return true;
        }
        if self.handle_terminal_key_capture(keystroke, window, cx) {
            return true;
        }
        if self.handle_refactor_key_capture(keystroke, window, cx) {
            return true;
        }
        if self.handle_quick_fix_key_capture(keystroke, window, cx) {
            return true;
        }
        if self.handle_hover_doc_key_capture(keystroke, cx) {
            return true;
        }
        if self.completion_popup.is_open()
            && self.handle_completion_key_capture(keystroke, window, cx)
        {
            return true;
        }
        self.handle_parameter_info_key_capture(keystroke, cx)
    }

    /// Handles global right-terminal 3-state shortcuts (`KOVA-122`) and focused-terminal keys.
    fn handle_terminal_key_capture(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if is_toggle_terminal_maximize_shortcut(keystroke, cfg!(target_os = "macos")) {
            self.toggle_maximize_right_terminal(window, cx);
            cx.stop_propagation();
            return true;
        }
        if is_toggle_terminal_backtick_shortcut(keystroke, cfg!(target_os = "macos")) {
            self.toggle_right_terminal(window, cx);
            cx.stop_propagation();
            return true;
        }
        // Terminal focused: its own shortcuts first, `Cmd` chords to the IDE keymap, every
        // other key bubbles to the session (`Ctrl+C`, `Ctrl+W`, `Esc`, `j`/`k` …).
        if let Some(dock) = self.terminal_focused(window, cx) {
            if let Some(shortcut) = terminal_shortcut(keystroke, cfg!(target_os = "macos")) {
                self.run_terminal_shortcut(shortcut, &dock, window, cx);
                cx.stop_propagation();
                return true;
            }
            if !keystroke.modifiers.platform {
                return true;
            }
        }
        false
    }

    /// Routes a key to the open Query History overlay (`KOVA-068`). Returns `true` when the
    /// overlay is open and owned the key.
    fn handle_query_history_overlay_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.query_history_overlay.is_open() {
            return false;
        }
        match self
            .query_history_overlay
            .handle_key(keystroke, &self.query_history)
        {
            HistoryKeyOutcome::Close => {
                self.focus_active_editor(window, cx);
            }
            HistoryKeyOutcome::PasteSelected(entry_id) => {
                self.apply_history_modal_action(HistoryModalAction::Paste(entry_id), window, cx);
            }
            HistoryKeyOutcome::Consumed => {
                self.query_history_scroll.scroll_to_item(
                    self.query_history_overlay.selected_index(),
                    ScrollStrategy::Top,
                );
                cx.notify();
            }
            HistoryKeyOutcome::Ignored => {}
        }
        true
    }

    #[allow(
        clippy::too_many_lines,
        reason = "handles editor find bar, inline commit message, and global Cmd+Shift/Cmd+Opt shortcuts"
    )]
    fn handle_find_bar_capture(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if let Some(find_editor) = self
            .active_editor()
            .filter(|e| e.read(cx).has_find_bar_focus(window))
            .cloned()
        {
            let handled = find_editor.update(cx, |editor, cx| {
                editor.handle_find_bar_key(keystroke, window, cx)
            });
            if handled {
                cx.stop_propagation();
                cx.notify();
                return true;
            }
        }
        if self.handle_commit_dock_message_key(keystroke, window, cx) {
            cx.stop_propagation();
            return true;
        }
        if keystroke.key.eq_ignore_ascii_case("l")
            && keystroke.modifiers.shift
            && !keystroke.modifiers.alt
            && (if cfg!(target_os = "macos") {
                keystroke.modifiers.platform && !keystroke.modifiers.control
            } else {
                keystroke.modifiers.control && !keystroke.modifiers.platform
            })
        {
            self.send_selection_to_terminal(window, cx);
            cx.stop_propagation();
            return true;
        }
        if keystroke.key.eq_ignore_ascii_case("d")
            && keystroke.modifiers.shift
            && !keystroke.modifiers.alt
            && (if cfg!(target_os = "macos") {
                keystroke.modifiers.platform && !keystroke.modifiers.control
            } else {
                keystroke.modifiers.control && !keystroke.modifiers.platform
            })
        {
            self.open_sequenced_diff_review(window, cx);
            cx.stop_propagation();
            return true;
        }
        if keystroke.modifiers.alt
            && !keystroke.modifiers.shift
            && (if cfg!(target_os = "macos") {
                keystroke.modifiers.platform && !keystroke.modifiers.control
            } else {
                keystroke.modifiers.control && !keystroke.modifiers.platform
            })
        {
            match keystroke.key.as_str() {
                "]" | "down" => {
                    self.cycle_project_from_rail(true, window, cx);
                    cx.stop_propagation();
                    return true;
                }
                "[" | "up" => {
                    self.cycle_project_from_rail(false, window, cx);
                    cx.stop_propagation();
                    return true;
                }
                "right" => {
                    self.cycle_worktree_from_bar(true, cx);
                    cx.stop_propagation();
                    return true;
                }
                "left" => {
                    self.cycle_worktree_from_bar(false, cx);
                    cx.stop_propagation();
                    return true;
                }
                k if k.eq_ignore_ascii_case("p") => {
                    self.toggle_project_dropdown(window, cx);
                    cx.stop_propagation();
                    return true;
                }
                k if k.eq_ignore_ascii_case("b") => {
                    self.toggle_branches_popup(window, cx);
                    cx.stop_propagation();
                    return true;
                }
                _ => {}
            }
        }
        if keystroke.key == "escape"
            && !keystroke.modifiers.platform
            && !keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.shift
            && let Some(find_editor) = self
                .active_editor()
                .filter(|e| e.read(cx).is_find_bar_open())
                .cloned()
        {
            find_editor.update(cx, |editor, cx| editor.close_find_bar(true, window, cx));
            cx.stop_propagation();
            cx.notify();
            return true;
        }
        false
    }

    /// Resolves `keystroke` against the `JetBrains` keymap and runs the matched shell action.
    fn dispatch_keymap(
        &mut self,
        keystroke: &gpui::Keystroke,
        ctx: DispatchContext,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(stroke) = shortcut_stroke(keystroke) else {
            return;
        };
        let run_debug_active = self.is_run_debug_handoff_context();
        match self.keymap.dispatch_with_run_debug_context(
            stroke,
            ctx,
            run_debug_active,
            Instant::now(),
        ) {
            DispatchOutcome::Action(action) => {
                self.chord_hint = None;
                cx.stop_propagation();
                self.run_shell_action(action, window, cx);
                cx.notify();
            }
            DispatchOutcome::Pending { hint, epoch } => {
                self.chord_hint = Some(hint);
                Self::schedule_chord_timeout(epoch, window, cx);
                cx.stop_propagation();
                cx.notify();
            }
            DispatchOutcome::Cancelled => {
                self.chord_hint = None;
                cx.stop_propagation();
                cx.notify();
            }
            DispatchOutcome::Delegated(_) | DispatchOutcome::Unhandled => {
                if self.chord_hint.take().is_some() {
                    cx.notify();
                }
            }
        }
    }

    /// Clears the chord prefix after [`CHORD_TIMEOUT`] unless a newer key arrived (epoch).
    fn schedule_chord_timeout(epoch: u64, window: &Window, cx: &mut Context<'_, Self>) {
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(CHORD_TIMEOUT).await;
            this.update(cx, |shell, cx| {
                if shell.keymap.expire(epoch) {
                    shell.chord_hint = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Runs one keymap-resolved shell command.
    #[allow(
        clippy::too_many_lines,
        reason = "central shell action dispatcher covering all keymap and menu commands"
    )]
    fn run_shell_action(
        &mut self,
        action: ShellAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            ShellAction::ToggleTool(tool) => self.toggle_tool(tool, window, cx),
            ShellAction::ToggleFocusMode(variant) => self.toggle_focus_mode(variant, window, cx),
            ShellAction::ToggleTilingMode => {
                self.focus_tiling.toggle_density();
            }
            ShellAction::ToggleVimMode => self.set_vim_enabled(!self.vim_enabled, cx),
            ShellAction::FocusDirection(dir) => self.focus_direction(dir, window, cx),
            ShellAction::MoveTabToSplit(dir) => self.move_tab_to_split(dir, window, cx),
            ShellAction::ResizeSplit(dir) => {
                let axis = if dir.is_horizontal() {
                    SplitAxis::Horizontal
                } else {
                    SplitAxis::Vertical
                };
                let delta = if dir.is_backward() {
                    -RESIZE_SPLIT_STEP
                } else {
                    RESIZE_SPLIT_STEP
                };
                self.split_tree.resize_pane(self.active_pane, axis, delta);
            }
            ShellAction::Split(axis) => self.split_active_pane(axis, window, cx),
            ShellAction::CloseActiveTab => self.close_active_tab(window, cx),
            ShellAction::CycleTab(forward) => self.cycle_tab(forward, window, cx),
            ShellAction::Save => self.save_active(window, cx),
            ShellAction::DuplicateLine
            | ShellAction::StartNewLine
            | ShellAction::StartNewLineBefore
            | ShellAction::JoinLines
            | ShellAction::ToggleCase
            | ShellAction::JumpToMatchingBrace
            | ShellAction::ToggleLineComment
            | ShellAction::AddNextOccurrence
            | ShellAction::UnselectOccurrence
            | ShellAction::SelectAllOccurrences
            | ShellAction::DeleteLine
            | ShellAction::ToggleBlockComment
            | ShellAction::MoveLine(_)
            | ShellAction::ExtendSelection
            | ShellAction::ShrinkSelection
            | ShellAction::ReformatCode
            | ShellAction::EditorEscape
            | ShellAction::FoldRegion
            | ShellAction::UnfoldRegion
            | ShellAction::FoldAll
            | ShellAction::UnfoldAll
            | ShellAction::Find
            | ShellAction::Replace
            | ShellAction::FindNext
            | ShellAction::FindPrev => self.run_editor_shell_action(action, window, cx),
            ShellAction::FindInFiles => self.open_find_in_files(window, cx),
            ShellAction::HandoffToAgent => self.trigger_run_debug_handoff(cx),
            ShellAction::OpenSearchEverywhere => self.open_search_everywhere(window, cx),
            ShellAction::OpenCommandPalette => self.open_command_palette(window, cx),
            ShellAction::OpenSearchScope(scope) => self.open_search_scope(scope, window, cx),
            ShellAction::OpenRecentFiles => self.open_recent_files(window, cx),
            ShellAction::GoToLine => {
                self.close_parameter_info(cx);
                self.ex_line = Some(ExCommandLine::new(':'));
            }
            ShellAction::NextProblem => self.jump_adjacent_problem(true, window, cx),
            ShellAction::PrevProblem => self.jump_adjacent_problem(false, window, cx),
            ShellAction::BuildProject => self.build_project_action(cx),
            ShellAction::OpenBuildTools => {
                self.open_build_tools_in_center_host(BuildToolsEntryPoint::FindAction, window, cx);
            }
            ShellAction::RunContext => self.run_context_action(cx),
            ShellAction::RunLast => self.run_last_action(cx),
            ShellAction::RunAllTests => self.run_all_tests_action(cx),
            ShellAction::OpenSettings => self.open_settings(window, cx),
            ShellAction::CheckForUpdates => self.trigger_check_for_updates(window, cx),
            ShellAction::ToggleCommitPanel => self.toggle_commit_panel(window, cx),
            ShellAction::UpdateProject => self.pull_main_from_status_bar(cx),
            ShellAction::ToggleBranchesPopup => self.toggle_branches_popup(window, cx),
            ShellAction::DiffNextChange => self.git_view_navigate(true, cx),
            ShellAction::DiffPrevChange => self.git_view_navigate(false, cx),
            ShellAction::ShowGitLog => self.show_git_log(window, cx),
            ShellAction::ResolveConflicts => self.resolve_conflicts_action(window, cx),
            ShellAction::GoToDefinition => self.go_to_definition_at(None, window, cx),
            ShellAction::CompleteBasic => {
                self.trigger_completion(CompletionTriggerKind::Invoked, cx);
            }
            ShellAction::ParameterInfo => {
                self.trigger_parameter_info_at_caret(cx);
            }
            ShellAction::ShowIntentions => {
                self.trigger_quick_fix(None, cx);
            }
            ShellAction::RenameReference => {
                self.rename_reference_at_caret(window, cx);
            }
            ShellAction::RefactorThis => self.trigger_refactor_this(cx),
            ShellAction::Refactor(kind) => self.run_refactor(kind, window, cx),
            ShellAction::QuickDocumentation => {
                self.close_parameter_info(cx);
                self.trigger_quick_doc_at_caret(cx);
            }
            ShellAction::NavigateBack | ShellAction::LastEditLocation => {
                self.navigate_back(window, cx);
            }
            ShellAction::NavigateForward => self.navigate_forward(window, cx),
            ShellAction::CopyPath => self.copy_active_file_path(cx),
            ShellAction::GoToTest => self.go_to_test_file(window, cx),
            ShellAction::SelectInProject => {
                if self.dock_layout.left_open != Some(DockToolId::Project) {
                    self.dock_layout.left_open = Some(DockToolId::Project);
                }
                self.select_opened_file_in_tree(Some(window), cx);
            }
            ShellAction::DatabaseExecuteQuery => {
                self.execute_sql_at_caret_or_selection(cx);
            }
            ShellAction::DatabaseCancelQuery => {
                self.cancel_active_console_query(cx);
            }
            ShellAction::DatabaseShowHistory => {
                self.toggle_query_history_overlay(cx);
            }
            ShellAction::NewTaskWorktree => self.open_new_task_modal(cx),
            ShellAction::OpenBlockedQueue => {
                if self.blocked_queue.count() == 0 && self.total_terminal_attention_count(cx) > 0 {
                    self.jump_to_first_terminal_attention(window, cx);
                } else {
                    self.toggle_blocked_queue(cx);
                }
            }
            ShellAction::Debug(action) => self.run_debug_action(action, window, cx),
        }
    }

    // ---------------------------------------------------------------------------------------
    // Database Query Console & History (`KOVA-068`)
    // ---------------------------------------------------------------------------------------

    /// Returns the executed SQL query history store (`KOVA-068`).
    #[must_use]
    pub const fn query_history(&self) -> &QueryHistoryStore {
        &self.query_history
    }

    /// Returns the [`QueryConsoleState`] for the active tab, if it is a Query Console or SQL file.
    #[must_use]
    pub fn active_query_console(&self) -> Option<&QueryConsoleState> {
        let path = self.active_document_key()?;
        self.query_consoles.get(&path)
    }

    /// Opens a new independent Query Console tab bound to `source_id` and `default_schema`.
    pub fn open_query_console(
        &mut self,
        source_id: DataSourceId,
        default_schema: Option<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<TabId> {
        let console_seq = self.next_query_console_id;
        self.next_query_console_id = self.next_query_console_id.saturating_add(1);
        let source = self
            .db_explorer
            .source_entry(&source_id)
            .map(|e| &e.summary.config);
        let source_name =
            source.map_or_else(|| source_id.0.clone(), DataSourceConfig::effective_name);
        let schema = default_schema
            .or_else(|| source.and_then(|s| s.engine.default_schema().map(str::to_owned)))
            .or_else(|| self.db_explorer.schema_names(&source_id).into_iter().next());
        let dialect = source.map_or(SqlDialect::PostgreSql, |s| s.engine.to_sql_dialect());

        let path = console_virtual_path(&source_id, console_seq);
        let title = console_tab_title(&source_name, console_seq);
        let state = QueryConsoleState::new(
            QueryConsoleId(console_seq),
            Some(source_id.0),
            Some(source_name),
            schema,
            dialect,
        )
        .with_worktree_id(self.active_worktree_id());
        self.query_consoles.insert(path.clone(), state);

        let buffer = SharedBuffer::new(Buffer::from_text(""));
        self.documents.insert(path.clone(), buffer.clone());
        self.doc_states.insert(
            path.clone(),
            DocumentState::opened(None, buffer.version().as_u64(), true),
        );
        self.show_document(&path, buffer, None, window, cx);

        let tab_id = self.mark_active_tab_as_sql_console(&path, title);
        self.db_studio_active_tab = Some(db_studio::DbStudioTab::Console(path));
        self.sync_tab_bar_run_widget();
        cx.notify();
        tab_id
    }

    /// Binds an open SQL file tab (`path`) to `source_id` and optional `default_schema`.
    pub fn attach_sql_tab_to_source(
        &mut self,
        path: &Path,
        source_id: DataSourceId,
        default_schema: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        let source = self
            .db_explorer
            .source_entry(&source_id)
            .map(|e| &e.summary.config);
        let source_name =
            source.map_or_else(|| source_id.0.clone(), DataSourceConfig::effective_name);
        let schema = default_schema
            .or_else(|| source.and_then(|s| s.engine.default_schema().map(str::to_owned)))
            .or_else(|| self.db_explorer.schema_names(&source_id).into_iter().next());
        let dialect = source.map_or(SqlDialect::PostgreSql, |s| s.engine.to_sql_dialect());

        let active_wt = self.active_worktree_id();
        if let Some(console) = self.query_consoles.get_mut(path) {
            console.set_source(source_id.0, source_name, dialect, schema);
            if console.worktree_id.is_none() {
                console.set_worktree_id(active_wt);
            }
        } else {
            let console_id = QueryConsoleId(self.next_query_console_id);
            self.next_query_console_id = self.next_query_console_id.saturating_add(1);
            let mut state = QueryConsoleState::new(
                console_id,
                Some(source_id.0),
                Some(source_name),
                schema,
                dialect,
            )
            .with_worktree_id(active_wt);
            state.is_attached_file = !path.to_string_lossy().starts_with("kova-console://");
            self.query_consoles.insert(path.to_path_buf(), state);
        }
        cx.notify();
    }

    fn finish_sql_execution(
        &mut self,
        console_id: Option<QueryConsoleId>,
        execution_id: u64,
        duration_ms: u64,
        outcome: QueryOutcome,
    ) {
        let pending = self.pending_sql_executions.remove(&execution_id);
        let target_wt = pending.as_ref().and_then(|p| p.worktree_id.clone());
        let console = if let Some(ref wt) = target_wt
            && !self.matches_active_worktree(Some(wt))
        {
            self.snapshot_for_worktree_mut(wt).and_then(|snap| {
                if let Some(cid) = console_id {
                    snap.query_consoles
                        .values_mut()
                        .find(|c| c.console_id == cid)
                } else if let Some(ref p) = pending {
                    snap.query_consoles.get_mut(&p.console_path)
                } else {
                    None
                }
            })
        } else if let Some(cid) = console_id {
            self.query_consoles
                .values_mut()
                .find(|c| c.console_id == cid)
        } else if let Some(ref p) = pending {
            self.query_consoles.get_mut(&p.console_path)
        } else {
            None
        };

        if let Some(console) = console {
            match &outcome {
                QueryOutcome::Succeeded { row_count } => {
                    console.apply_finished(execution_id, duration_ms, *row_count);
                }
                QueryOutcome::Failed { message } => {
                    console.apply_failed(execution_id, duration_ms, message.clone());
                }
                QueryOutcome::Cancelled => {
                    console.apply_cancelled(execution_id);
                }
            }
        }

        if let Some(p) = pending {
            self.query_history.record(
                p.source_id,
                p.source_name,
                p.schema,
                p.sql,
                p.started_at_ms,
                duration_ms,
                outcome,
            );
        }
    }

    fn send_database_command(&self, cmd: DatabaseCommand) {
        if let Some(sink) = &self.db_sink {
            sink(cmd);
        }
    }

    /// Executes `EXPLAIN` for the SQL statement at caret or active selection (`KOVA-109`).
    pub fn execute_active_sql_explain(&mut self, cx: &mut Context<'_, Self>) {
        self.run_sql_at_caret_or_selection(true, cx);
    }

    fn execute_sql_at_caret_or_selection(&mut self, cx: &mut Context<'_, Self>) {
        self.run_sql_at_caret_or_selection(false, cx);
    }

    fn run_sql_at_caret_or_selection(&mut self, explain: bool, cx: &mut Context<'_, Self>) {
        let Some(path) = self.active_document_key() else {
            return;
        };
        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        let (text, cursor_byte, selection) = {
            let ed = editor.read(cx);
            let sel = ed.selections().primary().range();
            let sel_opt = (sel.start < sel.end).then_some(sel);
            (
                ed.shared_buffer().snapshot().text(),
                ed.state().primary_head(),
                sel_opt,
            )
        };

        match resolve_execution_target(&text, cursor_byte, selection) {
            Some(SqlExecutionTarget::Statement(stmt)) => {
                if let Some(sql) = text.get(stmt.exec_range) {
                    self.execute_sql_in_console_with_mode(&path, sql.to_owned(), explain, cx);
                }
            }
            Some(SqlExecutionTarget::Selection { range, statements }) => {
                let sql = if statements.len() == 1 {
                    text.get(statements[0].exec_range.clone()).unwrap_or("")
                } else {
                    text.get(range).unwrap_or("")
                };
                if !sql.trim().is_empty() {
                    self.execute_sql_in_console_with_mode(&path, sql.to_owned(), explain, cx);
                }
            }
            None => {
                self.set_notice(StatusKind::Info, "No SQL statement at caret".to_owned(), cx);
            }
        }
    }

    fn execute_sql_in_console(
        &mut self,
        console_path: &Path,
        sql: String,
        cx: &mut Context<'_, Self>,
    ) {
        self.execute_sql_in_console_with_mode(console_path, sql, false, cx);
    }

    #[allow(
        clippy::too_many_lines,
        reason = "validates KOVA-107 read-only write policy, wraps EXPLAIN, tracks pending worktree execution, and dispatches ExecuteSql"
    )]
    fn execute_sql_in_console_with_mode(
        &mut self,
        console_path: &Path,
        sql: String,
        explain: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let execution_id = self.next_sql_execution_id;
        let active_worktree_id = self.active_worktree_id();
        let (console_id, source_id, source_name, schema, tx_mode, console_dialect) = {
            let Some(console) = self.query_consoles.get(console_path) else {
                return;
            };
            let Some(source_id) = console.source_id.clone() else {
                self.set_notice(
                    StatusKind::Info,
                    "Select a Data Source in the console header first.".to_owned(),
                    cx,
                );
                return;
            };
            if console.is_running() {
                self.set_notice(
                    StatusKind::Info,
                    "A SQL query is already running in this console.".to_owned(),
                    cx,
                );
                return;
            }
            let source_name = console
                .source_name
                .clone()
                .unwrap_or_else(|| source_id.clone());
            (
                console.console_id,
                source_id,
                source_name,
                console.schema.clone(),
                console.tx_mode,
                console.dialect,
            )
        };

        let source_cfg = self
            .db_explorer
            .source_entry(&DataSourceId(source_id.clone()))
            .map(|e| e.summary.config.clone());
        let engine = source_cfg.as_ref().map_or_else(
            || crate::database::DbEngine::from(console_dialect),
            |c| c.engine,
        );
        let environment = source_cfg
            .as_ref()
            .map_or(crate::database::EnvironmentTag::None, |c| c.environment);
        let effective_read_only = source_cfg
            .as_ref()
            .is_some_and(DataSourceConfig::effective_read_only)
            || self.console_read_only.contains(console_path);

        let effective_sql = if explain {
            kova_tools::db::wrap_explain_sql(&sql, engine.to_dialect())
        } else {
            sql
        };
        let is_explain = explain || kova_tools::db::is_explain_sql(&effective_sql);

        // Enforce KOVA-107 read-only / PROD write policy before dispatching to the host.
        if let Err(err) = kova_tools::db::ensure_read_only_sql(effective_read_only, &effective_sql)
        {
            self.next_sql_execution_id = self.next_sql_execution_id.saturating_add(1);
            let info = SqlErrorInfo::from_db_error(&err, effective_sql.clone(), 0);
            if let Some(console) = self.query_consoles.get_mut(console_path) {
                console.apply_failed(execution_id, 0, info.message.clone());
            }
            self.db_results.apply_event(DatabaseEvent::QueryStarted {
                query_id: execution_id,
                console_id: Some(console_id),
                worktree_id: active_worktree_id,
                tab_title: if is_explain {
                    format!("EXPLAIN #{execution_id}")
                } else {
                    format!("Query #{execution_id}")
                },
                source_id: DataSourceId(source_id),
                source_name,
                engine,
                environment,
                sql: effective_sql,
                editable_target: None,
                is_explain,
            });
            self.db_results.apply_event(DatabaseEvent::QueryFailed {
                query_id: execution_id,
                console_id: Some(console_id),
                error: info.clone(),
            });
            self.dock_layout.bottom_open = Some(DockToolId::DatabaseResults);
            self.set_notice(StatusKind::Error, info.message, cx);
            cx.notify();
            return;
        }

        self.next_sql_execution_id = self.next_sql_execution_id.saturating_add(1);
        if let Some(console) = self.query_consoles.get_mut(console_path) {
            console.apply_started(execution_id);
        }
        let started_at_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis()),
        )
        .unwrap_or(u64::MAX);
        self.pending_sql_executions.insert(
            execution_id,
            PendingSqlExecution {
                console_path: console_path.to_path_buf(),
                worktree_id: active_worktree_id.clone(),
                source_id: source_id.clone(),
                source_name,
                schema: schema.clone(),
                sql: effective_sql.clone(),
                started_at_ms,
            },
        );
        let cmd = DatabaseCommand::ExecuteSql {
            console_id,
            execution_id,
            worktree_id: active_worktree_id,
            source_id: DataSourceId(source_id),
            schema,
            sql: effective_sql,
            transaction_mode: tx_mode,
            max_rows: DEFAULT_PREVIEW_ROW_LIMIT,
            is_explain,
        };
        self.send_database_command(cmd);
        cx.notify();
    }

    fn cancel_active_console_query(&mut self, cx: &mut Context<'_, Self>) {
        let Some(path) = self.active_document_key() else {
            return;
        };
        let Some(console) = self.query_consoles.get(&path) else {
            return;
        };
        if let Some(execution_id) = console.running_execution_id() {
            let cmd = DatabaseCommand::CancelQuery {
                query_id: execution_id,
            };
            self.send_database_command(cmd);
            cx.notify();
        }
    }

    fn toggle_query_history_overlay(&mut self, cx: &mut Context<'_, Self>) {
        if self.query_history_overlay.is_open() {
            self.query_history_overlay.close();
            cx.notify();
            return;
        }
        let Some(tab_id) = self
            .panes
            .get(&self.active_pane)
            .and_then(|p| p.tabs.active_tab_id())
        else {
            return;
        };
        let source_id = self
            .active_document_key()
            .and_then(|p| self.query_consoles.get(&p))
            .and_then(|c| c.source_id.clone());
        self.query_history_overlay.open_for(
            self.active_pane,
            tab_id,
            source_id,
            &self.query_history,
        );
        cx.notify();
    }

    #[allow(
        clippy::too_many_lines,
        reason = "handles every Query Console header dropdown, execution, transaction, and history action"
    )]
    fn handle_console_header_action(
        &mut self,
        path: &Path,
        action: ConsoleHeaderAction,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            ConsoleHeaderAction::ToggleSourceDropdown => {
                if let Some(console) = self.query_consoles.get_mut(path) {
                    console.active_dropdown =
                        if console.active_dropdown == Some(ConsoleDropdownKind::DataSource) {
                            None
                        } else {
                            Some(ConsoleDropdownKind::DataSource)
                        };
                }
            }
            ConsoleHeaderAction::ToggleSchemaDropdown => {
                if let Some(console) = self.query_consoles.get_mut(path) {
                    console.active_dropdown =
                        if console.active_dropdown == Some(ConsoleDropdownKind::Schema) {
                            None
                        } else {
                            Some(ConsoleDropdownKind::Schema)
                        };
                }
            }
            ConsoleHeaderAction::SelectSource(source_id) => {
                let Some(src) = self
                    .db_explorer
                    .source_entry(&source_id)
                    .map(|e| e.summary.config.clone())
                else {
                    return;
                };
                let default_schema = src
                    .engine
                    .default_schema()
                    .map(str::to_owned)
                    .or_else(|| self.db_explorer.schema_names(&source_id).into_iter().next());
                let source_name = src.effective_name();
                if let Some(console) = self.query_consoles.get_mut(path) {
                    console.set_source(
                        src.id.0,
                        source_name.clone(),
                        src.engine.to_sql_dialect(),
                        default_schema,
                    );
                    if !console.is_attached_file {
                        let new_title = console_tab_title(&source_name, console.console_id.0);
                        for pane in self.panes.values_mut() {
                            if let Some(tab_id) = pane.tabs.find_by_path(path).map(|t| t.id) {
                                pane.tabs.set_title(tab_id, new_title.clone());
                            }
                        }
                    }
                }
            }
            ConsoleHeaderAction::SelectSchema(schema) => {
                if let Some(console) = self.query_consoles.get_mut(path) {
                    console.set_schema(Some(schema));
                }
            }
            ConsoleHeaderAction::Run => {
                self.execute_sql_at_caret_or_selection(cx);
                return;
            }
            ConsoleHeaderAction::Explain => {
                self.execute_active_sql_explain(cx);
                return;
            }
            ConsoleHeaderAction::Stop => {
                self.cancel_active_console_query(cx);
                return;
            }
            ConsoleHeaderAction::ToggleTxMode => {
                let cmd = if let Some(console) = self.query_consoles.get_mut(path) {
                    let mode = console.toggle_tx_mode();
                    console
                        .source_id
                        .as_ref()
                        .map(|sid| DatabaseCommand::SetTransactionMode {
                            console_id: console.console_id,
                            source_id: DataSourceId(sid.clone()),
                            mode,
                        })
                } else {
                    None
                };
                if let Some(cmd) = cmd {
                    self.send_database_command(cmd);
                }
            }
            ConsoleHeaderAction::Commit => {
                let cmd = self.query_consoles.get(path).and_then(|console| {
                    console
                        .source_id
                        .as_ref()
                        .map(|sid| DatabaseCommand::CommitTransaction {
                            console_id: console.console_id,
                            source_id: DataSourceId(sid.clone()),
                        })
                });
                if let Some(cmd) = cmd {
                    self.send_database_command(cmd);
                }
            }
            ConsoleHeaderAction::Rollback => {
                let cmd = self.query_consoles.get(path).and_then(|console| {
                    console
                        .source_id
                        .as_ref()
                        .map(|sid| DatabaseCommand::RollbackTransaction {
                            console_id: console.console_id,
                            source_id: DataSourceId(sid.clone()),
                        })
                });
                if let Some(cmd) = cmd {
                    self.send_database_command(cmd);
                }
            }
            ConsoleHeaderAction::ToggleHistory => {
                self.toggle_query_history_overlay(cx);
                return;
            }
            ConsoleHeaderAction::ToggleReadOnly => {
                if !self.console_read_only.remove(path) {
                    self.console_read_only.insert(path.to_path_buf());
                }
            }
        }
        cx.notify();
    }

    fn apply_history_modal_action(
        &mut self,
        action: HistoryModalAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            HistoryModalAction::Close => {
                self.query_history_overlay.close();
                self.focus_active_editor(window, cx);
                return;
            }
            HistoryModalAction::ToggleScope => {
                self.query_history_overlay.toggle_scope(&self.query_history);
            }
            HistoryModalAction::ClearUnpinned => {
                self.query_history.clear_unpinned();
                self.query_history_overlay
                    .clamp_selection(&self.query_history);
            }
            HistoryModalAction::SelectIndex(idx) => {
                self.query_history_overlay
                    .select_index(idx, &self.query_history);
            }
            HistoryModalAction::Paste(id) => {
                self.apply_history_sql_to_console(id, false, window, cx);
                return;
            }
            HistoryModalAction::ReplaceAndRun(id) => {
                self.apply_history_sql_to_console(id, true, window, cx);
                return;
            }
            HistoryModalAction::Copy(id) => {
                if let Some(entry) = self.query_history.get(id) {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(entry.sql.clone()));
                }
            }
            HistoryModalAction::TogglePin(id) => {
                self.query_history.toggle_pin(id);
            }
            HistoryModalAction::Delete(id) => {
                self.query_history.remove(id);
                self.query_history_overlay
                    .clamp_selection(&self.query_history);
            }
        }
        cx.notify();
    }

    fn apply_history_sql_to_console(
        &mut self,
        id: u64,
        replace_and_run: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(sql) = self.query_history.get(id).map(|e| e.sql.clone()) else {
            return;
        };
        let target = self.query_history_overlay.target_console();
        self.query_history_overlay.close();
        let target_pane = target.map_or(self.active_pane, |(p, _)| p);
        if let Some((_, tab_id)) = target
            && let Some(pane) = self.panes.get_mut(&target_pane)
        {
            pane.tabs.select_tab(tab_id);
        }
        let Some(pane) = self.panes.get(&target_pane) else {
            cx.notify();
            return;
        };
        let target_path = pane.tabs.active_tab().and_then(|t| t.path.clone());
        if let Some(editor) = pane.active_editor().cloned() {
            editor.update(cx, |ed, cx| {
                if replace_and_run {
                    let sel = ed.selections().primary().range();
                    if sel.start < sel.end {
                        ed.replace_byte_range(sel, &sql, window, cx);
                        return;
                    }
                    let head = ed.state().primary_head();
                    let text = ed.shared_buffer().snapshot().text();
                    if let Some(stmt) = statement_at_cursor(&text, head) {
                        let span = if sql.trim_end().ends_with(';') {
                            stmt.full_range
                        } else {
                            stmt.exec_range
                        };
                        ed.replace_byte_range(span, &sql, window, cx);
                        return;
                    }
                }
                let head = ed.state().primary_head();
                let snippet = if head > 0 {
                    format!("\n{sql}")
                } else {
                    sql.clone()
                };
                ed.insert_text_at_caret(&snippet, window, cx);
            });
            window.focus(editor.read(cx).focus_handle());
        }
        if replace_and_run && let Some(path) = target_path {
            self.execute_sql_in_console(&path, sql, cx);
            return;
        }
        cx.notify();
    }

    fn run_editor_shell_action(
        &mut self,
        action: ShellAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        let active_key = self.active_document_key();
        let comment_prefix = line_comment_prefix(active_key.as_deref());
        let (block_open, block_close) = block_comment_delimiters(active_key.as_deref());
        let indent_width = usize::from(self.applied_settings.editor.tab_size).max(1);
        editor.update(cx, |editor, cx| match action {
            ShellAction::DuplicateLine => editor.duplicate_lines(window, cx),
            ShellAction::StartNewLine => editor.start_new_line(window, cx),
            ShellAction::StartNewLineBefore => editor.start_new_line_before(window, cx),
            ShellAction::JoinLines => editor.join_lines(window, cx),
            ShellAction::ToggleCase => editor.toggle_case(window, cx),
            ShellAction::JumpToMatchingBrace => editor.jump_to_matching_brace(window, cx),
            ShellAction::ToggleLineComment => {
                editor.toggle_line_comment(comment_prefix, window, cx);
            }
            ShellAction::AddNextOccurrence => editor.add_next_occurrence(window, cx),
            ShellAction::UnselectOccurrence => editor.unselect_occurrence(window, cx),
            ShellAction::SelectAllOccurrences => editor.select_all_occurrences(window, cx),
            ShellAction::DeleteLine => editor.delete_lines(window, cx),
            ShellAction::ToggleBlockComment => {
                editor.toggle_block_comment(block_open, block_close, window, cx);
            }
            ShellAction::MoveLine(up) => editor.move_lines(up, window, cx),
            ShellAction::ExtendSelection => editor.extend_selection(window, cx),
            ShellAction::ShrinkSelection => editor.shrink_selection(window, cx),
            ShellAction::ReformatCode => editor.reformat_code(indent_width, window, cx),
            ShellAction::EditorEscape => editor.escape_editor(window, cx),
            ShellAction::FoldRegion => editor.fold_region(window, cx),
            ShellAction::UnfoldRegion => editor.unfold_region(window, cx),
            ShellAction::FoldAll => editor.fold_all(window, cx),
            ShellAction::UnfoldAll => editor.unfold_all(window, cx),
            ShellAction::Find => editor.open_find_bar(false, window, cx),
            ShellAction::Replace => editor.open_find_bar(true, window, cx),
            ShellAction::FindNext => editor.find_next(window, cx),
            ShellAction::FindPrev => editor.find_prev(window, cx),
            _ => {}
        });
    }

    /// `Cmd+Shift+C` / `Ctrl+Shift+C`: copies the active file's workspace-relative path and
    /// 1-based caret line number (`path:line`) to the system clipboard.
    fn copy_active_file_path(&mut self, cx: &mut Context<'_, Self>) {
        let Some(path) = self.active_document_key() else {
            return;
        };
        let display = self
            .project
            .root_owned()
            .and_then(|root| path.strip_prefix(&root).ok().map(Path::to_path_buf))
            .unwrap_or(path);
        let line = self.current_status(cx).cursor_line.max(1);
        let formatted = format!("{}:{line}", display.display());
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(formatted.clone()));
        self.set_notice(StatusKind::Info, format!("Copied {formatted}"), cx);
    }

    /// `Cmd+Shift+T` / `Ctrl+Shift+T`: switches between the active source file and its
    /// corresponding test file (Java, Kotlin, TypeScript/React, JavaScript, Rust).
    fn go_to_test_file(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(active) = self.active_document_key() else {
            return;
        };
        let candidates = test_counterpart_candidates(&active);
        if let Some(target) = candidates.into_iter().find(|p| p.is_file()) {
            self.open_path(&target, None, window, cx);
        } else {
            self.set_notice(
                StatusKind::Info,
                "No matching test/source file found".to_owned(),
                cx,
            );
        }
    }

    /// Installs the host *Go to Definition* resolver (`KOVA-051`).
    pub fn set_definition_sink(&mut self, sink: DefinitionSink) {
        self.definition_sink = Some(sink);
    }

    /// Installs the host code-completion resolver (`KOVA-052`).
    pub fn set_completion_sink(&mut self, sink: CompletionSink) {
        self.completion_sink = Some(sink);
    }

    /// Installs the async database host command sink (`KOVA-067`).
    pub fn set_database_sink(&mut self, sink: DatabaseCommandSink) {
        self.db_sink = Some(sink);
    }

    /// Installs the host callback routing DDL payloads to the target worktree's agent (`KOVA-107`).
    pub fn set_ddl_agent_sink(&mut self, sink: DdlAgentSink) {
        self.ddl_agent_sink = Some(sink);
    }

    /// Installs the host callback routing DB Results / EXPLAIN payloads to the active worktree's agent (`KOVA-109`).
    pub fn set_db_result_agent_sink(&mut self, sink: DbResultAgentSink) {
        self.db_result_agent_sink = Some(sink);
    }

    /// Packages the active DB Results or `EXPLAIN` tab (redacting secrets in SQL values,
    /// source config, and output) and routes it directly to the active worktree's agent (`KOVA-109`).
    ///
    /// Does not require typing an `@db` mention. On error, preserves DB Results state intact.
    ///
    /// # Errors
    ///
    /// Returns an actionable error string when there is no active worktree, no active DB result tab,
    /// or the configured agent sink rejects/fails delivery.
    pub fn trigger_send_active_db_result_to_agent(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> Result<DbResultAgentPayload, String> {
        let Some(ctx) = self.active_worktree.clone() else {
            let msg = "No active worktree to route DB Results to agent".to_owned();
            self.set_notice(StatusKind::Error, msg.clone(), cx);
            return Err(msg);
        };
        let Some(tab) = self.db_results.active_tab().cloned() else {
            let msg = "No active DB Results or EXPLAIN tab to send to agent".to_owned();
            self.set_notice(StatusKind::Info, msg.clone(), cx);
            return Err(msg);
        };
        let source_cfg = self
            .db_explorer
            .source_entry(&tab.source_id)
            .map(|e| &e.summary.config);
        let payload =
            build_db_result_agent_payload(ctx.project_id, ctx.worktree_id, &tab, source_cfg);
        let kind_title = payload.kind.title();
        let outcome = match self.db_result_agent_sink.as_ref() {
            Some(sink) => sink(payload.clone()),
            None => Err("no active worktree agent connected".to_owned()),
        };
        match outcome {
            Ok(()) => {
                self.set_notice(
                    StatusKind::Info,
                    format!("Sent {kind_title} to active worktree agent"),
                    cx,
                );
                cx.notify();
                Ok(payload)
            }
            Err(err) => {
                self.set_notice(
                    StatusKind::Error,
                    format!("Failed to send {kind_title} to agent: {err}"),
                    cx,
                );
                cx.notify();
                Err(err)
            }
        }
    }

    /// Triggers `"Send DDL to Agent"` for the currently selected schema/table/object in the
    /// Database Explorer, capturing `(ProjectId, WorktreeId)` at invocation time (`KOVA-107`).
    ///
    /// On missing worktree, non-DDL selection, or missing host sink, surfaces an error notice
    /// while preserving the current explorer selection.
    pub fn trigger_send_selected_ddl_to_agent(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(ctx) = self.active_worktree.clone() else {
            self.set_notice(
                StatusKind::Error,
                "No active worktree to route DDL to agent".to_owned(),
                cx,
            );
            return;
        };
        let Some(cmd) = self
            .db_explorer
            .send_ddl_to_agent_for_selected(ctx.project_id, ctx.worktree_id)
        else {
            self.set_notice(
                StatusKind::Info,
                "Select a schema, table, view, index, sequence, or function to send DDL to agent"
                    .to_owned(),
                cx,
            );
            return;
        };
        if self.db_sink.is_none() {
            self.set_notice(
                StatusKind::Error,
                "Database backend unavailable; could not send DDL to agent".to_owned(),
                cx,
            );
            return;
        }
        self.dispatch_database_command(cmd, window, cx);
    }

    pub(super) fn trigger_send_object_ddl_to_agent(
        &mut self,
        source_id: DataSourceId,
        object_kind: crate::database::DbObjectKind,
        schema: Option<String>,
        name: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(ctx) = self.active_worktree.clone() else {
            self.set_notice(
                StatusKind::Error,
                "No active worktree to route DDL to agent".to_owned(),
                cx,
            );
            return;
        };
        if self.db_sink.is_none() {
            self.set_notice(
                StatusKind::Error,
                "Database backend unavailable; could not send DDL to agent".to_owned(),
                cx,
            );
            return;
        }
        self.dispatch_database_command(
            DatabaseCommand::SendDdlToAgent {
                source_id,
                object_kind,
                schema,
                name,
                project_id: ctx.project_id,
                worktree_id: ctx.worktree_id,
            },
            window,
            cx,
        );
    }

    fn route_ddl_agent_payload(&mut self, payload: DdlAgentPayload, cx: &mut Context<'_, Self>) {
        let object_name = payload.name.clone();
        let outcome = match self.ddl_agent_sink.as_ref() {
            Some(sink) => sink(payload),
            None => Err("no active worktree agent connected".to_owned()),
        };
        match outcome {
            Ok(()) => self.set_notice(
                StatusKind::Info,
                format!("Sent DDL for `{object_name}` to worktree agent"),
                cx,
            ),
            Err(err) => self.set_notice(
                StatusKind::Error,
                format!("Failed to send DDL for `{object_name}` to agent: {err}"),
                cx,
            ),
        }
    }

    /// Returns the headless `Database` explorer model (`KOVA-067`).
    #[must_use]
    pub const fn database_explorer(&self) -> &DatabaseExplorerModel {
        &self.db_explorer
    }

    /// Returns a mutable reference to the headless `Database` explorer model (`KOVA-067`).
    #[must_use]
    pub const fn database_explorer_mut(&mut self) -> &mut DatabaseExplorerModel {
        &mut self.db_explorer
    }

    /// Applies an asynchronous [`DatabaseEvent`] emitted by the host backend (`KOVA-067`, `KOVA-068` & `KOVA-069`).
    pub fn apply_database_event(
        &mut self,
        event: DatabaseEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            DatabaseEvent::TestConnectionResult {
                request_id,
                outcome,
            } => {
                if let Some(modal) = self.add_source_modal.as_mut() {
                    modal.apply_test_result(request_id, outcome);
                    cx.notify();
                }
            }
            DatabaseEvent::OpenQueryConsoleRequested {
                source_id,
                default_schema,
            } => {
                self.open_query_console(source_id, default_schema, window, cx);
            }
            DatabaseEvent::TransactionStateChanged {
                console_id,
                mode,
                in_transaction,
            } => {
                if let Some(console) = self
                    .query_consoles
                    .values_mut()
                    .find(|c| c.console_id == console_id)
                {
                    console.apply_transaction_state(mode, in_transaction);
                    cx.notify();
                }
            }
            DatabaseEvent::DdlGenerated { title, sql } => {
                self.open_generated_sql_tab(title, &sql, window, cx);
            }
            DatabaseEvent::DdlAgentReady { payload } => {
                self.route_ddl_agent_payload(payload, cx);
                cx.notify();
            }
            DatabaseEvent::DdlSentToAgentResult {
                object_name,
                outcome,
                ..
            } => {
                match outcome {
                    Ok(()) => self.set_notice(
                        StatusKind::Info,
                        format!("Sent DDL for `{object_name}` to worktree agent"),
                        cx,
                    ),
                    Err(err) => self.set_notice(
                        StatusKind::Error,
                        format!("Failed to send DDL for `{object_name}` to agent: {err}"),
                        cx,
                    ),
                }
                cx.notify();
            }
            DatabaseEvent::QueryStarted { .. }
            | DatabaseEvent::QuerySucceeded { .. }
            | DatabaseEvent::StatementExecuted { .. }
            | DatabaseEvent::QueryFailed { .. }
            | DatabaseEvent::QueryCancelled { .. }
            | DatabaseEvent::DmlBatchFinished { .. } => {
                // Apply DB results first while `pending_sql_executions` still holds worktree ownership,
                // then update console state & history.
                let cloned = event.clone();
                self.apply_db_results_event(event, window, cx);
                self.record_query_event_for_console(&cloned);
            }
            other => {
                self.db_explorer.apply_event(other);
                cx.notify();
            }
        }
    }

    fn record_query_event_for_console(&mut self, event: &DatabaseEvent) {
        match event {
            DatabaseEvent::QueryStarted {
                query_id,
                console_id: Some(cid),
                worktree_id,
                ..
            } => {
                let console = if let Some(wt) = worktree_id.as_ref()
                    && !self.matches_active_worktree(Some(wt))
                {
                    self.snapshot_for_worktree_mut(wt).and_then(|snap| {
                        snap.query_consoles
                            .values_mut()
                            .find(|c| c.console_id == *cid)
                    })
                } else {
                    self.query_consoles
                        .values_mut()
                        .find(|c| c.console_id == *cid)
                };
                if let Some(console) = console {
                    console.apply_started(*query_id);
                }
            }
            DatabaseEvent::QuerySucceeded { query_id, page } => {
                let row_count = page.total_rows.or(Some(page.rows.len() as u64));
                self.finish_sql_execution(
                    None,
                    *query_id,
                    page.execution_ms,
                    QueryOutcome::Succeeded { row_count },
                );
            }
            DatabaseEvent::StatementExecuted {
                query_id,
                affected_rows,
                execution_ms,
                ..
            } => {
                self.finish_sql_execution(
                    None,
                    *query_id,
                    *execution_ms,
                    QueryOutcome::Succeeded {
                        row_count: Some(*affected_rows),
                    },
                );
            }
            DatabaseEvent::QueryFailed {
                query_id,
                console_id,
                error,
            } => {
                self.finish_sql_execution(
                    *console_id,
                    *query_id,
                    error.execution_ms,
                    QueryOutcome::Failed {
                        message: error.message.clone(),
                    },
                );
            }
            DatabaseEvent::QueryCancelled {
                query_id,
                execution_ms,
            } => {
                self.finish_sql_execution(None, *query_id, *execution_ms, QueryOutcome::Cancelled);
            }
            _ => {}
        }
    }

    /// Dispatches a [`DatabaseCommand`] to the host sink, updating UI state for `JumpToData` and `OpenQueryConsole`.
    pub fn dispatch_database_command(
        &mut self,
        cmd: DatabaseCommand,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let DatabaseCommand::OpenQueryConsole {
            ref source_id,
            ref default_schema,
        } = cmd
        {
            self.open_query_console(source_id.clone(), default_schema.clone(), window, cx);
        }
        if let DatabaseCommand::JumpToData {
            ref source_id,
            ref schema,
            ref table,
            ..
        } = cmd
        {
            let (query_id, title) = self.db_results.begin_jump_to_data_loading(
                source_id.clone(),
                schema.as_deref(),
                table,
            );
            self.open_or_update_db_result_editor_tab(source_id, &title, query_id, window, cx);
        }
        let missing_notice = match &cmd {
            DatabaseCommand::JumpToData { table, limit, .. } => Some(format!(
                "Jump to Data queued: SELECT * FROM {table} LIMIT {limit}"
            )),
            _ => None,
        };
        if let Some(sink) = self.db_sink.clone() {
            sink(cmd);
        } else if let Some(msg) = missing_notice {
            self.set_notice(StatusKind::Info, msg, cx);
        }
        cx.notify();
    }

    pub(super) fn duplicate_data_source(
        &mut self,
        source_id: &DataSourceId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(existing) = self.db_explorer.source_config(source_id).cloned() else {
            return;
        };
        let copy_id = DataSourceId(format!("{}-copy", existing.id.0));
        let mut copy = DataSourceConfig {
            id: copy_id.clone(),
            name: format!("{} (copy)", existing.effective_name()),
            secret_ref: match existing.secret_ref {
                SecretRef::Keychain(_) => SecretRef::Keychain(copy_id),
                SecretRef::SessionOnly => SecretRef::SessionOnly,
                SecretRef::Prompt => SecretRef::Prompt,
            },
            ..existing
        };
        if self.db_explorer.source_config(&copy.id).is_some() {
            copy.id = DataSourceId(format!("{}-copy-2", source_id.0));
        }
        self.db_explorer.upsert_source(DataSourceSummary {
            config: copy.clone(),
            status: ConnectionStatus::default(),
        });
        self.dispatch_database_command(
            DatabaseCommand::SaveDataSource {
                config: copy,
                secrets: DataSourceSecrets::default(),
                is_edit: false,
            },
            window,
            cx,
        );
        cx.notify();
    }

    fn open_generated_sql_tab(
        &mut self,
        title: String,
        sql: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let file_name = if title.to_ascii_lowercase().ends_with(".sql") {
            title
        } else {
            format!("{title}.sql")
        };
        let key = PathBuf::from(format!("<ddl>/{file_name}"));
        let shared = SharedBuffer::new(Buffer::from_text(sql));
        self.doc_states.insert(
            key.clone(),
            DocumentState::opened(None, shared.version().as_u64(), true),
        );
        self.documents.insert(key.clone(), shared.clone());
        self.show_document(&key, shared, None, window, cx);
        cx.notify();
    }

    /// Returns the headless code-completion popup state (`KOVA-052`).
    #[must_use]
    pub const fn completion_popup(&self) -> &CompletionPopupState {
        &self.completion_popup
    }

    /// Current cursor navigation history (`Back`/`Forward`).
    #[must_use]
    pub const fn nav_history(&self) -> &NavigationHistory {
        &self.nav_history
    }

    fn current_nav_location(&self, cx: &Context<'_, Self>) -> Option<NavLocation> {
        let path = self.active_document_key()?;
        let (line, col) = self.active_editor()?.read(cx).primary_cursor_position();
        Some(NavLocation::new(path, line, col))
    }

    fn dispatch_definition_to_sink(
        &mut self,
        byte_override: Option<usize>,
        cx: &Context<'_, Self>,
    ) -> bool {
        let Some(sink) = self.definition_sink.clone() else {
            return false;
        };
        let Some((request, _snapshot)) = self.prepare_definition_request(byte_override, cx) else {
            return true;
        };
        sink(request);
        true
    }

    fn prepare_definition_request(
        &mut self,
        byte_override: Option<usize>,
        cx: &Context<'_, Self>,
    ) -> Option<(DefinitionRequest, BufferSnapshot)> {
        let source_path = self.active_document_key()?;
        let editor = self.active_editor()?.clone();
        let (snapshot, primary_head, (origin_line, origin_col)) = {
            let editor = editor.read(cx);
            (
                editor.snapshot(),
                editor.state().primary_head(),
                editor.primary_cursor_position(),
            )
        };
        let cursor_byte = byte_override.unwrap_or(primary_head);
        let origin = NavLocation::new(source_path.clone(), origin_line, origin_col);

        let request_id = self.next_definition_request_id;
        self.next_definition_request_id = self.next_definition_request_id.wrapping_add(1);
        self.pending_definition_request = Some((request_id, origin));

        let open_buffers: Vec<(PathBuf, String)> = self
            .documents
            .iter()
            .map(|(path, buf)| (path.clone(), buf.snapshot().text()))
            .collect();
        let workspace_files: Vec<PathBuf> = self
            .project_tree
            .file_paths()
            .map(Path::to_path_buf)
            .collect();
        let source_text = snapshot.text();

        Some((
            DefinitionRequest {
                request_id,
                project_root: self.project.root_owned(),
                source_path,
                source_text,
                cursor_byte,
                line: origin_line,
                column: origin_col,
                open_buffers,
                workspace_files,
            },
            snapshot,
        ))
    }

    fn go_to_definition_at(
        &mut self,
        byte_override: Option<usize>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.dispatch_definition_to_sink(byte_override, cx) {
            return;
        }
        let Some((request, snapshot)) = self.prepare_definition_request(byte_override, cx) else {
            return;
        };
        let request_id = request.request_id;

        // Fallback for standalone shell / demo mode without a host sink: run Level-1 locally.
        let Some(query) =
            extract_symbol_query(&snapshot, &request.source_path, request.cursor_byte)
        else {
            self.apply_definition_result(
                request_id,
                DefinitionOutcome::NoSymbolAtCursor,
                window,
                cx,
            );
            return;
        };
        let project_root = request.project_root;
        let source_text = request.source_text;
        let open_buffers = request.open_buffers;
        let workspace_files = request.workspace_files;
        if project_root.is_none() {
            let outcome = match resolve_local_definition(
                &query,
                &source_text,
                &open_buffers,
                None,
                &workspace_files,
            ) {
                Some(hit) => DefinitionOutcome::Found {
                    target: DefinitionTargetKind::WorkspaceFile { rel_path: hit.path },
                    line: hit.line,
                    column: hit.column,
                    symbol_name: hit.symbol_name,
                },
                None => DefinitionOutcome::NotFound {
                    symbol_name: query.ident,
                },
            };
            self.apply_definition_result(request_id, outcome, window, cx);
            return;
        }

        let job = cx.background_executor().spawn(async move {
            match resolve_local_definition(
                &query,
                &source_text,
                &open_buffers,
                project_root.as_deref(),
                &workspace_files,
            ) {
                Some(hit) => DefinitionOutcome::Found {
                    target: DefinitionTargetKind::WorkspaceFile { rel_path: hit.path },
                    line: hit.line,
                    column: hit.column,
                    symbol_name: hit.symbol_name,
                },
                None => DefinitionOutcome::NotFound {
                    symbol_name: query.ident,
                },
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = job.await;
            this.update_in(cx, |this, window, cx| {
                this.apply_definition_result(request_id, outcome, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Applies the asynchronous *Go to Definition* outcome from the host (`KOVA-051`).
    pub fn apply_definition_result(
        &mut self,
        request_id: u64,
        outcome: DefinitionOutcome,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some((pending_id, origin)) = self.pending_definition_request.clone() else {
            return;
        };
        if pending_id != request_id {
            return;
        }
        self.pending_definition_request = None;

        match outcome {
            DefinitionOutcome::Found {
                target,
                line,
                column,
                symbol_name: _,
            } => {
                let target_path = match &target {
                    DefinitionTargetKind::WorkspaceFile { rel_path } => rel_path.clone(),
                    DefinitionTargetKind::ExternalFile { path, .. } => path.clone(),
                    DefinitionTargetKind::DecompiledClass { cache_file, .. } => cache_file.clone(),
                };
                if target_path != origin.path || line != origin.line || column != origin.column {
                    self.nav_history.push(origin);
                }
                self.doc_notice = None;
                match target {
                    DefinitionTargetKind::WorkspaceFile { rel_path } => {
                        self.open_path(&rel_path, Some((line, column)), window, cx);
                    }
                    DefinitionTargetKind::ExternalFile { path, read_only } => {
                        if read_only || is_read_only_tree_path(&path) {
                            self.open_external_read_only_file(path, line, column, window, cx);
                        } else {
                            self.open_path(&path, Some((line, column)), window, cx);
                        }
                    }
                    DefinitionTargetKind::DecompiledClass {
                        fqcn,
                        cache_file,
                        source_text,
                    } => {
                        self.read_only_docs.insert(cache_file.clone());
                        let shared = self
                            .documents
                            .entry(cache_file.clone())
                            .or_insert_with(|| SharedBuffer::new(Buffer::from_text(&source_text)))
                            .clone();
                        let rev = shared.version().as_u64();
                        self.doc_states
                            .entry(cache_file.clone())
                            .or_insert_with(|| DocumentState::opened(None, rev, false));
                        self.show_document(&cache_file, shared, Some((line, column)), window, cx);
                        self.doc_notice =
                            Some((StatusKind::Info, format!("Decompiled {fqcn} (read-only)")));
                    }
                }
            }
            DefinitionOutcome::NotFound { symbol_name } => {
                self.doc_notice = Some((
                    StatusKind::Info,
                    format!("No definition found for '{symbol_name}'"),
                ));
            }
            DefinitionOutcome::NoSymbolAtCursor => {
                self.doc_notice = Some((
                    StatusKind::Info,
                    "Place caret on a symbol to go to definition".to_owned(),
                ));
            }
            DefinitionOutcome::Error(message) => {
                self.doc_notice = Some((StatusKind::Warning, message));
            }
        }
        cx.notify();
    }

    fn open_external_read_only_file(
        &mut self,
        path: PathBuf,
        line: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(shared) = self.documents.get(&path).cloned() {
            self.read_only_docs.insert(path.clone());
            self.show_document(&path, shared, Some((line, column)), window, cx);
            return;
        }
        let read = cx.background_executor().spawn({
            let path = path.clone();
            async move { std::fs::read_to_string(path) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = read.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(text) => {
                    this.read_only_docs.insert(path.clone());
                    let shared = this
                        .documents
                        .entry(path.clone())
                        .or_insert_with(|| SharedBuffer::new(Buffer::from_text(&text)))
                        .clone();
                    let rev = shared.version().as_u64();
                    this.doc_states
                        .entry(path.clone())
                        .or_insert_with(|| DocumentState::opened(None, rev, false));
                    this.show_document(&path, shared, Some((line, column)), window, cx);
                }
                Err(err) => {
                    this.report_open_error(format!("Cannot open {}: {err}", path.display()), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn navigate_back(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(current) = self.current_nav_location(cx) else {
            return;
        };
        let Some(target) = self.nav_history.go_back(current) else {
            self.doc_notice = Some((StatusKind::Info, "No previous location".to_owned()));
            cx.notify();
            return;
        };
        self.navigate_to_location(&target, window, cx);
    }

    fn navigate_forward(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(current) = self.current_nav_location(cx) else {
            return;
        };
        let Some(target) = self.nav_history.go_forward(current) else {
            self.doc_notice = Some((StatusKind::Info, "No forward location".to_owned()));
            cx.notify();
            return;
        };
        self.navigate_to_location(&target, window, cx);
    }

    fn navigate_to_location(
        &mut self,
        target: &NavLocation,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.doc_notice = None;
        if let Some(shared) = self.documents.get(&target.path).cloned() {
            self.show_document(
                &target.path,
                shared,
                Some((target.line, target.column)),
                window,
                cx,
            );
        } else {
            self.open_path(&target.path, Some((target.line, target.column)), window, cx);
        }
        cx.notify();
    }

    /// Opens the *Search Everywhere* modal (or switches to the next scope tab if already open)
    /// and transfers GPUI focus away from the active editor (`KOVA-050`).
    pub fn open_search_everywhere(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.search_everywhere.is_open() {
            self.search_everywhere.next_scope();
            window.focus(self.search_everywhere.focus_handle());
            cx.notify();
            return;
        }
        let return_focus = window.focused(cx);
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_parameter_info(cx);
        self.ex_line = None;
        self.keymap.reset();
        self.chord_hint = None;
        let entries = self.collect_search_entries();
        self.search_everywhere.open(entries, return_focus);
        self.schedule_search_symbol_indexing(cx);
        window.focus(self.search_everywhere.focus_handle());
        cx.notify();
    }

    /// Opens the explicit *Command Palette* (`⌘K` / `Ctrl+K`, `KOVA-115`) by reusing the
    /// existing Search Everywhere overlay pre-focused on [`SearchScope::Actions`] (no second
    /// search palette is created).
    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.open_search_scope(SearchScope::Actions, window, cx);
    }

    /// Opens *Search Everywhere* pre-focused on `scope` (`Cmd+O`, `Cmd+Shift+O`, `Cmd+Alt+O`, `Cmd+Shift+A`).
    pub fn open_search_scope(
        &mut self,
        scope: SearchScope,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.search_everywhere.is_open()
            && !self.search_everywhere.state().is_recent_files_mode()
        {
            self.search_everywhere.set_scope(scope);
            window.focus(self.search_everywhere.focus_handle());
            cx.notify();
            return;
        }
        let return_focus = window.focused(cx);
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_parameter_info(cx);
        self.ex_line = None;
        self.keymap.reset();
        self.chord_hint = None;
        let entries = self.collect_search_entries();
        self.search_everywhere
            .open_with_scope(entries, scope, return_focus);
        self.schedule_search_symbol_indexing(cx);
        window.focus(self.search_everywhere.focus_handle());
        cx.notify();
    }

    /// Opens *Recent Files* (`Cmd+E` / `Ctrl+E`) in MRU order.
    pub fn open_recent_files(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let return_focus = window.focused(cx);
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_parameter_info(cx);
        self.ex_line = None;
        self.keymap.reset();
        self.chord_hint = None;
        self.search_symbol_index_task = None;
        let entries = self.collect_recent_file_entries();
        self.search_everywhere
            .open_recent_files(entries, return_focus);
        window.focus(self.search_everywhere.focus_handle());
        cx.notify();
    }

    fn collect_recent_file_entries(&self) -> Vec<SearchEntry> {
        let mut seen = HashSet::new();
        let mut ordered = Vec::new();
        for path in &self.recent_files {
            if seen.insert(path.clone()) {
                ordered.push(path.clone());
            }
        }
        let mut open_paths: Vec<PathBuf> = self.documents.keys().cloned().collect();
        open_paths.sort();
        for path in open_paths {
            if seen.insert(path.clone()) {
                ordered.push(path);
            }
        }
        ordered
            .into_iter()
            .map(|path| {
                let title = file_title(&path);
                let subtitle = path
                    .parent()
                    .map(|parent| parent.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let match_text = path.to_string_lossy().into_owned();
                SearchEntry {
                    kind: SearchEntryKind::File,
                    icon: file_search_icon(&title),
                    title,
                    subtitle,
                    match_text,
                    shortcut_hint: None,
                    target: SearchTarget::File { path, line: None },
                }
            })
            .collect()
    }

    fn jump_adjacent_problem(
        &mut self,
        next: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let current_file = self
            .active_document_key()
            .map(|p| p.to_string_lossy().into_owned());
        let (line, col) = self
            .active_editor()
            .map_or((1, 1), |e| e.read(cx).primary_cursor_position());
        let target = if next {
            self.bottom_panel
                .next_problem_index(current_file.as_deref(), line, col)
        } else {
            self.bottom_panel
                .prev_problem_index(current_file.as_deref(), line, col)
        };
        let Some(idx) = target else {
            self.set_notice(
                StatusKind::Info,
                "No problems found in project".to_owned(),
                cx,
            );
            return;
        };
        self.jump_to_problem(idx, window, cx);
    }

    /// Opens *Find in Files* (`Cmd+Shift+F` / `Ctrl+Shift+F`) and starts an off-thread scan.
    pub fn open_find_in_files(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let return_focus = window.focused(cx);
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_parameter_info(cx);
        self.ex_line = None;
        self.keymap.reset();
        self.chord_hint = None;
        let prefill = self
            .active_editor()
            .and_then(|e| e.read(cx).primary_selection_text())
            .filter(|s| !s.contains('\n'));
        let generation = self.find_in_files.open(prefill.as_deref(), return_focus);
        window.focus(self.find_in_files.focus_handle());
        self.schedule_find_in_files_search(generation, cx);
        cx.notify();
    }

    /// Closes *Find in Files*, optionally restoring saved focus.
    pub(crate) fn close_find_in_files(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.find_in_files.is_open() {
            return;
        }
        self.find_in_files_task = None;
        let return_focus = self.find_in_files.close();
        if restore_focus {
            if let Some(handle) = return_focus {
                window.focus(&handle);
            } else {
                self.focus_active_editor(window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_find_in_files_case_sensitive(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let generation = self.find_in_files.state_mut().toggle_case_sensitive();
        window.focus(self.find_in_files.focus_handle());
        self.schedule_find_in_files_search(generation, cx);
        cx.notify();
    }

    fn handle_find_in_files_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match self.find_in_files.handle_key(keystroke) {
            FindInFilesKeyOutcome::Close => self.close_find_in_files(true, window, cx),
            FindInFilesKeyOutcome::Activate { index, split } => {
                self.activate_find_in_files_hit(index, split, window, cx);
            }
            FindInFilesKeyOutcome::QueryChanged => {
                let generation = self.find_in_files.state_mut().begin_search();
                self.schedule_find_in_files_search(generation, cx);
                cx.notify();
            }
            FindInFilesKeyOutcome::Consumed => cx.notify(),
            FindInFilesKeyOutcome::Ignored => {}
        }
    }

    fn schedule_find_in_files_search(&mut self, generation: u64, cx: &mut Context<'_, Self>) {
        let query = self.find_in_files.state().query().text().to_owned();
        if query.is_empty() {
            self.find_in_files_task = None;
            return;
        }
        let case_sensitive = self.find_in_files.state().case_sensitive();
        let module_scope = self
            .find_in_files
            .state()
            .module_scope()
            .or_else(|| self.project_tree.scope_prefix())
            .map(Path::to_path_buf);
        let open_buffers: Vec<(PathBuf, String)> = self
            .documents
            .iter()
            .filter(|(path, _)| {
                module_scope
                    .as_deref()
                    .is_none_or(|scope| path.starts_with(scope))
            })
            .map(|(path, buf)| (path.clone(), buf.snapshot().text()))
            .collect();
        let project_root = self.project.root_owned();
        let workspace_files: Vec<PathBuf> = self
            .project_tree
            .file_paths()
            .filter(|path| {
                module_scope
                    .as_deref()
                    .is_none_or(|scope| path.starts_with(scope))
            })
            .map(Path::to_path_buf)
            .collect();

        let search = cx.background_executor().spawn(async move {
            search_text_in_buffers_and_paths(
                &query,
                case_sensitive,
                &open_buffers,
                project_root.as_deref(),
                &workspace_files,
            )
        });
        self.find_in_files_task = Some(cx.spawn(async move |this, cx| {
            let hits = search.await;
            this.update(cx, |this, cx| {
                if this.find_in_files.state_mut().set_results(generation, hits) {
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Opens the *Find in Files* hit at `index` and closes the modal.
    pub(crate) fn activate_find_in_files_hit(
        &mut self,
        index: usize,
        split: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(hit) = self.find_in_files.hit(index).cloned() else {
            return;
        };
        self.find_in_files_task = None;
        drop(self.find_in_files.close());
        if split {
            self.split_active_pane(SplitAxis::Horizontal, window, cx);
        }
        self.open_path(&hit.path, Some((hit.line, hit.col)), window, cx);
        cx.notify();
    }

    pub(crate) fn render_find_in_files_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<Stateful<Div>> {
        let theme = cx.global::<KovaTheme>().clone();
        let selected = self.find_in_files.state().selected();
        let hits = self.find_in_files.state().hits();
        range
            .filter_map(|row| {
                hits.get(row)
                    .map(|hit| render_find_in_files_row(row, hit, row == selected, &theme, cx))
            })
            .collect()
    }

    fn render_find_in_files_overlay(&self, cx: &Context<'_, Self>) -> Option<Stateful<Div>> {
        if !self.find_in_files.is_open() {
            return None;
        }
        Some(
            self.find_in_files
                .render(cx.global::<KovaTheme>(), self.viewport_px, cx),
        )
    }

    /// Closes *Search Everywhere*, optionally restoring the saved [`FocusHandle`].
    pub(crate) fn close_search_everywhere(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.search_everywhere.is_open() {
            return;
        }
        self.search_symbol_index_task = None;
        let return_focus = self.search_everywhere.close();
        if restore_focus {
            if let Some(handle) = return_focus {
                window.focus(&handle);
            } else {
                self.focus_active_editor(window, cx);
            }
        }
        cx.notify();
    }

    /// Switches the active *Search Everywhere* scope tab and keeps modal focus.
    pub(crate) fn set_search_scope(
        &mut self,
        scope: SearchScope,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.search_everywhere.set_scope(scope);
        window.focus(self.search_everywhere.focus_handle());
        cx.notify();
    }

    fn handle_search_everywhere_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match self.search_everywhere.handle_key(keystroke) {
            SearchKeyOutcome::Close => self.close_search_everywhere(true, window, cx),
            SearchKeyOutcome::Activate { index, split } => {
                self.activate_search_hit(index, split, window, cx);
            }
            SearchKeyOutcome::Consumed => cx.notify(),
            SearchKeyOutcome::Ignored => {}
        }
    }

    /// Executes the *Search Everywhere* hit at `index` and closes the modal.
    pub(crate) fn activate_search_hit(
        &mut self,
        index: usize,
        split: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(hit) = self.search_everywhere.hit(index).cloned() else {
            return;
        };
        self.search_symbol_index_task = None;
        let return_focus = self.search_everywhere.close();
        match hit.entry.target {
            SearchTarget::File { path, line } => {
                if split {
                    self.split_active_pane(SplitAxis::Horizontal, window, cx);
                }
                self.open_path(&path, line.map(|l| (l, 1)), window, cx);
            }
            SearchTarget::Symbol { path, line, col } => {
                if split {
                    self.split_active_pane(SplitAxis::Horizontal, window, cx);
                }
                if let Some(path) = path {
                    self.open_path(&path, Some((line, col)), window, cx);
                } else if let Some(editor) = self.active_editor().cloned() {
                    editor.update(cx, |editor, cx| editor.set_cursor_position(line, col, cx));
                    self.focus_active_editor(window, cx);
                }
            }
            SearchTarget::Action(action) => {
                if let Some(handle) = return_focus {
                    window.focus(&handle);
                } else {
                    self.focus_active_editor(window, cx);
                }
                self.run_shell_action(action, window, cx);
            }
        }
        cx.notify();
    }

    fn collect_search_entries(&self) -> Vec<SearchEntry> {
        let mut entries = Vec::new();
        let seen_classes = self.collect_structure_search_entries(&mut entries);
        self.collect_file_search_entries(seen_classes, &mut entries);
        self.collect_action_search_entries(&mut entries);
        entries
    }

    fn schedule_search_symbol_indexing(&mut self, cx: &mut Context<'_, Self>) {
        let mut skip_paths: HashSet<PathBuf> = HashSet::new();
        if !self.structure.items().is_empty()
            && let Some(active_key) = self.active_document_key()
        {
            skip_paths.insert(active_key);
        }
        let open_buffers: Vec<(PathBuf, String)> = self
            .documents
            .iter()
            .map(|(path, buf)| (path.clone(), buf.snapshot().text()))
            .collect();
        let project_root = self.project.root_owned();
        let workspace_files: Vec<PathBuf> = self
            .project_tree
            .file_paths()
            .map(Path::to_path_buf)
            .collect();
        let engine = self.syntax_engine.clone();

        let index_job = cx.background_executor().spawn(async move {
            index_js_ts_project_symbols(
                &open_buffers,
                project_root.as_deref(),
                &workspace_files,
                &skip_paths,
                engine,
            )
        });
        self.search_symbol_index_task = Some(cx.spawn(async move |this, cx| {
            let entries = index_job.await;
            this.update(cx, |this, cx| {
                if this.search_everywhere.is_open()
                    && !this.search_everywhere.state().is_recent_files_mode()
                {
                    this.search_everywhere.append_entries(entries);
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn collect_structure_search_entries(
        &self,
        entries: &mut Vec<SearchEntry>,
    ) -> HashSet<(String, Option<PathBuf>)> {
        let active_key = self.active_document_key();
        let mut seen_classes: HashSet<(String, Option<PathBuf>)> = HashSet::new();
        append_structure_search_entries(
            active_key.as_deref(),
            self.structure.items(),
            &mut seen_classes,
            entries,
        );
        seen_classes
    }

    fn collect_file_search_entries(
        &self,
        mut seen_classes: HashSet<(String, Option<PathBuf>)>,
        entries: &mut Vec<SearchEntry>,
    ) {
        let mut ordered_paths: Vec<PathBuf> = self.documents.keys().cloned().collect();
        ordered_paths.sort();
        let mut seen_paths: HashSet<PathBuf> = HashSet::new();
        for path in ordered_paths
            .into_iter()
            .chain(self.project_tree.file_paths().map(Path::to_path_buf))
        {
            if !seen_paths.insert(path.clone()) {
                continue;
            }
            let title = file_title(&path);
            let subtitle = path
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default();
            let match_text = path.to_string_lossy().into_owned();
            entries.push(SearchEntry {
                kind: SearchEntryKind::File,
                icon: file_search_icon(&title),
                title,
                subtitle: subtitle.clone(),
                match_text,
                shortcut_hint: None,
                target: SearchTarget::File {
                    path: path.clone(),
                    line: None,
                },
            });

            if let Some(ext) = path.extension().and_then(|e| e.to_str())
                && matches!(ext, "java" | "kt")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && stem
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_uppercase())
                && seen_classes.insert((stem.to_owned(), Some(path.clone())))
            {
                entries.push(SearchEntry {
                    kind: SearchEntryKind::Class,
                    title: stem.to_owned(),
                    subtitle,
                    match_text: stem.to_owned(),
                    icon: SearchEntryKind::Class.default_icon(),
                    shortcut_hint: None,
                    target: SearchTarget::File { path, line: None },
                });
            }
        }
    }

    fn collect_action_search_entries(&self, entries: &mut Vec<SearchEntry>) {
        let keymap_layer = jetbrains_keymap_layer_ref(self.keymap.platform());
        for desc in builtin_action_registry_ref().iter() {
            let Some(action) = ShellAction::from_action_id(&desc.id) else {
                continue;
            };
            if matches!(
                action,
                ShellAction::OpenSearchEverywhere
                    | ShellAction::OpenCommandPalette
                    | ShellAction::EditorEscape
            ) {
                continue;
            }
            let shortcut_hint = keymap_layer
                .chord_for_action(desc.id.as_str())
                .map(ToString::to_string);
            let title = desc.title.clone().into_owned();
            let subtitle = desc.id.as_str().to_owned();
            let match_text = format!("{title} {subtitle}");
            entries.push(SearchEntry {
                kind: SearchEntryKind::Action,
                title,
                subtitle,
                match_text,
                icon: SearchEntryKind::Action.default_icon(),
                shortcut_hint,
                target: SearchTarget::Action(action),
            });
        }
        entries.push(SearchEntry {
            kind: SearchEntryKind::Action,
            title: BUILD_TOOLS_ACTION_TITLE.to_owned(),
            subtitle: "build.build_tools".to_owned(),
            match_text: format!("{BUILD_TOOLS_ACTION_TITLE} maven gradle build tools"),
            icon: SearchEntryKind::Action.default_icon(),
            shortcut_hint: None,
            target: SearchTarget::Action(ShellAction::OpenBuildTools),
        });
    }

    pub(crate) fn render_search_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<Stateful<Div>> {
        let theme = cx.global::<KovaTheme>().clone();
        let selected = self.search_everywhere.state().selected();
        let hits = self.search_everywhere.state().hits();
        range
            .filter_map(|row| {
                hits.get(row)
                    .map(|hit| render_search_row(row, hit, row == selected, &theme, cx))
            })
            .collect()
    }

    fn render_search_everywhere_overlay(&self, cx: &Context<'_, Self>) -> Option<Stateful<Div>> {
        if !self.search_everywhere.is_open() {
            return None;
        }
        Some(
            self.search_everywhere
                .render(cx.global::<KovaTheme>(), self.viewport_px, cx),
        )
    }

    /// Installs the host writer that persists `settings.toml` edits made in the Settings view.
    pub fn set_settings_sink(&mut self, sink: SettingsWriteSink) {
        self.settings_sink = Some(DebugSink(sink));
    }

    /// Whether the Settings overlay is open.
    #[must_use]
    pub const fn is_settings_open(&self) -> bool {
        self.settings_open
    }

    /// The Settings overlay state, once it has been opened.
    #[must_use]
    pub const fn settings_view(&self) -> Option<&SettingsView> {
        self.settings_view.as_ref()
    }

    /// Settings currently applied to the workspace.
    #[must_use]
    pub const fn applied_settings(&self) -> &KovaSettings {
        &self.applied_settings
    }

    /// Opens the Settings overlay (`Cmd+,` / `Ctrl+Alt+S`), building it on first use.
    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.settings_view.is_none() {
            match SettingsView::from_source(self.settings_source.as_ref()) {
                Ok(mut view) => {
                    if let Some(message) = self.settings_error.clone() {
                        view.set_load_error(message);
                    }
                    self.settings_view = Some(view);
                }
                Err(err) => {
                    self.set_notice(
                        StatusKind::Error,
                        format!("Settings unavailable: {err}"),
                        cx,
                    );
                    return;
                }
            }
        }
        self.settings_open = true;
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_parameter_info(cx);
        self.ex_line = None;
        self.keymap.reset();
        self.chord_hint = None;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    /// Closes the Settings overlay and returns focus to the active editor.
    pub fn close_settings(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.settings_open {
            return;
        }
        let outcome = self
            .settings_view
            .as_mut()
            .map_or(SettingsKeyOutcome::Ignored, SettingsView::commit_editing);
        if outcome == SettingsKeyOutcome::Changed {
            self.persist_settings(cx);
        }
        self.settings_open = false;
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    /// Accepts a `settings.toml` snapshot read by the host after a watcher reload (or at
    /// startup): refreshes the open form (ignoring echoes of our own writes) and applies the
    /// settings to the workspace.
    pub fn update_settings_source(&mut self, source: SettingsSource, cx: &mut Context<'_, Self>) {
        if let Some(view) = self.settings_view.as_mut()
            && let ReloadOutcome::Invalid(message) = view.apply_source(&source)
        {
            self.set_notice(StatusKind::Warning, format!("settings.toml: {message}"), cx);
        }
        let parsed = match &source.contents {
            Some(contents) => {
                SettingsDocument::from_toml_str(contents).map(|d| d.settings().clone())
            }
            None => Ok(KovaSettings::default()),
        };
        self.settings_source = Some(source);
        if let Ok(settings) = parsed {
            self.settings_error = None;
            self.apply_settings(settings, cx);
        }
        cx.notify();
    }

    /// Shows a `settings.toml` reload failure in the Settings banner (Last-Known-Good stays).
    pub fn report_settings_error(&mut self, message: String, cx: &mut Context<'_, Self>) {
        self.settings_error = Some(message.clone());
        if let Some(view) = self.settings_view.as_mut() {
            view.set_load_error(message);
            cx.notify();
        }
    }

    /// Reports the result of a background `settings.toml` write.
    pub fn finish_settings_write(
        &mut self,
        result: Result<(), String>,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(view) = self.settings_view.as_mut() {
            view.set_write_error(result.as_ref().err().cloned());
        }
        if let Err(message) = result {
            self.set_notice(
                StatusKind::Error,
                format!("Could not write settings.toml: {message}"),
                cx,
            );
        }
        cx.notify();
    }

    /// Routes a key to the open Settings overlay.
    fn handle_settings_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let m = &keystroke.modifiers;
        let command = m.platform || m.control || m.alt;
        // `Cmd+,` / `Ctrl+,` / `Ctrl+Alt+S` toggle the overlay closed again.
        let toggle =
            (command && keystroke.key == ",") || (m.control && m.alt && keystroke.key == "s");
        if toggle {
            self.close_settings(window, cx);
            return;
        }
        let Some(view) = self.settings_view.as_mut() else {
            return;
        };
        let outcome = view.handle_key(SettingsKey {
            key: &keystroke.key,
            text: keystroke.key_char.as_deref(),
            shift: m.shift,
            command,
        });
        self.finish_settings_outcome(outcome, window, cx);
    }

    /// Handles a click inside the Settings overlay.
    pub(crate) fn settings_click(
        &mut self,
        click: SettingsClick,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(view) = self.settings_view.as_mut() else {
            return;
        };
        let outcome = view.click(click);
        self.finish_settings_outcome(outcome, window, cx);
    }

    fn finish_settings_outcome(
        &mut self,
        outcome: SettingsKeyOutcome,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match outcome {
            SettingsKeyOutcome::Ignored => return,
            SettingsKeyOutcome::Handled => {}
            SettingsKeyOutcome::Changed => self.persist_settings(cx),
            SettingsKeyOutcome::OpenFile(path) => {
                self.close_settings(window, cx);
                self.open_config_file(path, window, cx);
            }
            SettingsKeyOutcome::Close => self.close_settings(window, cx),
        }
        cx.notify();
    }

    /// Applies the form's settings to the workspace and hands the document to the host writer.
    fn persist_settings(&mut self, cx: &mut Context<'_, Self>) {
        let Some(view) = self.settings_view.as_ref() else {
            return;
        };
        let settings = view.settings().clone();
        let file_broken = view.model().load_error().is_some();
        let request = view.settings_path().map(|path| SettingsWriteRequest {
            path: path.clone(),
            document: view.model().document().clone(),
        });
        match (request, self.settings_sink.as_ref()) {
            // Never overwrite a hand-edited file that does not parse: the user's edits and
            // comments would be lost (NFR-1). The change applies to this session only.
            _ if file_broken => self.set_notice(
                StatusKind::Warning,
                "settings.toml has errors — fix the file to save changes from Settings".to_owned(),
                cx,
            ),
            (Some(request), Some(sink)) => (sink.0)(request),
            _ => self.set_notice(
                StatusKind::Warning,
                "settings.toml is not available yet — the change applies to this session only"
                    .to_owned(),
                cx,
            ),
        }
        self.apply_settings(settings, cx);
    }

    /// Applies the settings that differ from [`Self::applied_settings`] to the live workspace:
    /// Vim mode, editor font, tiling density, dock sizes and the status bar. The theme is
    /// switched by the host watcher, which owns the theme registry.
    pub fn apply_settings(&mut self, settings: KovaSettings, cx: &mut Context<'_, Self>) {
        let previous = std::mem::replace(&mut self.applied_settings, settings);
        let next = &self.applied_settings;
        if next.editor.vim_mode != previous.editor.vim_mode
            && next.editor.vim_mode != self.vim_enabled
        {
            self.set_vim_enabled(next.editor.vim_mode, cx);
        }
        let next = &self.applied_settings;
        if next.ui.focus_mode != previous.ui.focus_mode {
            let density = if next.ui.focus_mode {
                LayoutDensity::Tiling
            } else {
                LayoutDensity::Islands
            };
            self.set_layout_density(density, cx);
        }
        let next = &self.applied_settings;
        if (next.ui.sidebar_width - previous.ui.sidebar_width).abs() > f64::EPSILON {
            let width = f64_to_f32(next.ui.sidebar_width);
            self.dock_layout.set_left_width(width);
            self.dock_layout.set_right_width(width);
        }
        if (next.ui.bottom_panel_height - previous.ui.bottom_panel_height).abs() > f64::EPSILON {
            self.dock_layout
                .set_bottom_height(f64_to_f32(next.ui.bottom_panel_height));
        }
        self.show_status_bar = next.ui.show_status_bar;
        if next.editor.font_family != previous.editor.font_family
            || (next.editor.font_size - previous.editor.font_size).abs() > f64::EPSILON
        {
            let (family, size) = editor_font(next);
            for pane in self.panes.values() {
                for editor in pane.editors.values() {
                    editor.update(cx, |editor, cx| editor.set_font(&family, size, cx));
                }
            }
        }
        let next = &self.applied_settings;
        if next.terminal != previous.terminal
            || next.editor.font_family != previous.editor.font_family
        {
            if let Some((dock, _)) = &self.terminal {
                let launch = TerminalLaunch::from_settings(self.project.root_owned(), next);
                dock.update(cx, |dock, cx| dock.set_launch(launch, cx));
            }
            for (root, (dock, _)) in &self.worktree_terminals {
                let launch = TerminalLaunch::from_settings(Some(root.clone()), next);
                dock.update(cx, |dock, cx| dock.set_launch(launch, cx));
            }
        }
        cx.notify();
    }

    /// Opens an absolute config file (`settings.toml`, `keymap.toml`) in an editor tab; the
    /// file is read on the background executor.
    pub fn open_config_file(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let read = cx.background_executor().spawn({
            let path = path.clone();
            async move {
                match std::fs::read_to_string(&path) {
                    Ok(text) => Ok(Some(text)),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(err) => Err(err.to_string()),
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let text = read.await;
            this.update_in(cx, |this, window, cx| match text {
                Ok(text) => {
                    let buffer = text.map(|t| Buffer::from_text(&t));
                    this.open_document(path, buffer, None, None, window, cx);
                }
                Err(err) => {
                    this.report_open_error(format!("Cannot open {}: {err}", path.display()), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Enables or disables modal Vim editing in every open editor (`ToggleVimMode`).
    /// Buffers, scroll offsets, cursors and undo history are kept.
    pub fn set_vim_enabled(&mut self, enabled: bool, cx: &mut Context<'_, Self>) {
        self.vim_enabled = enabled;
        if !enabled {
            self.ex_line = None;
        }
        for pane in self.panes.values() {
            for editor in pane.editors.values() {
                editor.update(cx, |editor, cx| editor.set_vim_enabled(enabled, cx));
            }
        }
        self.keymap.reset();
        self.chord_hint = None;
        cx.notify();
    }

    /// Whether modal Vim editing is enabled.
    #[must_use]
    pub const fn is_vim_enabled(&self) -> bool {
        self.vim_enabled
    }

    /// Sets the island spacing preset (`UiSettings::focus_mode` = [`LayoutDensity::Tiling`]).
    pub fn set_layout_density(&mut self, density: LayoutDensity, cx: &mut Context<'_, Self>) {
        if self.focus_tiling.density() != density {
            self.focus_tiling.toggle_density();
            cx.notify();
        }
    }

    /// Focus Mode and density state.
    #[must_use]
    pub const fn focus_tiling(&self) -> &FocusTilingController {
        &self.focus_tiling
    }

    /// Toggles Focus Mode (`Cmd+Shift+F12` hides the docks, `Ctrl+Alt+Z` / `:only` also hides
    /// the stripes) and restores the saved docks and focus on the second press.
    pub fn toggle_focus_mode(
        &mut self,
        variant: FocusModeVariant,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let split_tree = &self.split_tree;
        let result = self.focus_tiling.toggle_focus_mode(
            variant,
            &mut self.dock_layout,
            self.active_pane,
            |pane| split_tree.contains(pane),
        );
        match result {
            FocusToggle::Entered(_) | FocusToggle::VariantChanged(_) => {
                self.focus_active_editor(window, cx);
            }
            FocusToggle::Restored(FocusedRegion::EditorPane(pane)) => {
                self.set_active_pane(pane, cx);
                self.focus_active_editor(window, cx);
            }
            FocusToggle::Restored(region) => self.focus_dock(region, window, cx),
        }
        self.emit_save_session(cx);
    }

    /// On-screen rectangles of every visible island, mirroring [`Self::render`].
    fn region_rects(&self) -> Vec<(FocusedRegion, crate::dock::LayoutRect)> {
        crate::dock::compute_region_rects(
            self.viewport_px.0,
            self.viewport_px.1,
            &self.dock_layout,
            &self.split_tree,
            self.focus_tiling.density(),
            !self.focus_tiling.hides_stripes(),
        )
    }

    /// Moves keyboard focus to the neighbouring island in `dir` (no wrap-around).
    fn focus_direction(&mut self, dir: Direction, window: &mut Window, cx: &mut Context<'_, Self>) {
        let rects = self.region_rects();
        match crate::dock::find_neighbor_pane(&rects, self.dock_layout.focused, dir) {
            Some(FocusedRegion::EditorPane(pane)) => {
                self.set_active_pane(pane, cx);
                self.focus_active_editor(window, cx);
            }
            Some(region) => self.focus_dock(region, window, cx),
            None => {}
        }
    }

    /// Moves the active tab into the neighbouring split in `dir`, creating that split when
    /// there is none (and the pane keeps at least one other tab).
    fn move_tab_to_split(
        &mut self,
        dir: Direction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let source = self.active_pane;
        let Some((tab, path)) = self
            .panes
            .get(&source)
            .and_then(|pane| pane.tabs.active_tab())
            .and_then(|tab| tab.path.clone().map(|path| (tab.id, path)))
        else {
            return;
        };
        let Some(buffer) = self.documents.get(&path).cloned() else {
            return;
        };
        let position = self
            .active_editor()
            .map(|editor| editor.read(cx).primary_cursor_position());
        let editor_rects: Vec<_> = self
            .region_rects()
            .into_iter()
            .filter(|(region, _)| matches!(region, FocusedRegion::EditorPane(_)))
            .collect();
        let neighbour =
            crate::dock::find_neighbor_pane(&editor_rects, FocusedRegion::EditorPane(source), dir);
        let target = if let Some(FocusedRegion::EditorPane(pane)) = neighbour {
            pane
        } else {
            let tab_count = self.panes.get(&source).map_or(0, |p| p.tabs.tab_count());
            if tab_count < 2 {
                return;
            }
            let new_id = PaneId(self.split_tree.max_pane_id() + 1);
            let axis = if dir.is_horizontal() {
                SplitAxis::Horizontal
            } else {
                SplitAxis::Vertical
            };
            let split = if dir.is_backward() {
                self.split_tree.split_pane_before(source, axis, new_id)
            } else {
                self.split_tree.split_pane(source, axis, new_id)
            };
            if !split {
                return;
            }
            self.panes.insert(new_id, PaneState::new(new_id));
            new_id
        };
        let source_md_mode = self
            .panes
            .get(&source)
            .and_then(|pane| pane.markdown_modes.get(&tab))
            .copied();
        self.active_pane = target;
        self.show_document(&path, buffer, position, window, cx);
        if let Some(mode) = source_md_mode
            && let Some(target_pane) = self.panes.get_mut(&target)
            && let Some(target_tab) = target_pane.tabs.active_tab_id()
        {
            target_pane.set_markdown_mode(target_tab, mode);
        }
        self.detach_tab(source, tab);
        self.set_active_pane(target, cx);
        self.drop_unused_documents();
        self.focus_active_editor(window, cx);
    }

    /// Removes `tab` from `pane` without moving focus; closes the pane when it becomes empty.
    fn detach_tab(&mut self, pane: PaneId, tab: TabId) {
        let Some(state) = self.panes.get_mut(&pane) else {
            return;
        };
        state.remove_tab_state(tab);
        if state.tabs.tab_count() == 0 && self.split_tree.close(pane) {
            self.panes.remove(&pane);
        }
    }

    fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.close_parameter_info(cx);
        let pane = self.active_pane;
        if let Some(tab) = self.panes.get(&pane).and_then(|p| p.tabs.active_tab_id()) {
            self.close_tab(pane, tab, window, cx);
        }
    }

    /// Handles one key while the Ex / search command line is open.
    fn handle_ex_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(line) = self.ex_line.as_mut() else {
            return;
        };
        let m = &keystroke.modifiers;
        let event = if m.control || m.platform {
            if m.control && matches!(keystroke.key.as_str(), "c" | "[") {
                ExLineEvent::Cancelled
            } else {
                ExLineEvent::Ignored
            }
        } else {
            match keystroke.key_char.as_deref() {
                Some(text)
                    if !text.is_empty()
                        && !text.chars().any(char::is_control)
                        && keystroke.key != "enter" =>
                {
                    line.insert(text)
                }
                _ => line.handle_named_key(&keystroke.key),
            }
        };
        match event {
            ExLineEvent::Submitted { prefix, text } => {
                self.ex_line = None;
                self.run_ex_line(prefix, &text, window, cx);
            }
            ExLineEvent::Cancelled => {
                self.ex_line = None;
                if let Some(editor) = self.active_editor().cloned() {
                    editor.update(cx, EditorView::force_vim_normal);
                }
            }
            ExLineEvent::Edited | ExLineEvent::Ignored => {}
        }
        cx.notify();
    }

    /// Executes a submitted `:` command (search prompts report that search is not available).
    fn run_ex_line(
        &mut self,
        prefix: char,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(editor) = self.active_editor().cloned() {
            editor.update(cx, EditorView::force_vim_normal);
        }
        if prefix != ':' {
            self.set_notice(
                StatusKind::Info,
                format!("Search ({prefix}) is not available yet"),
                cx,
            );
            return;
        }
        let command = match parse_ex_command(text) {
            Ok(command) => command,
            Err(err) => {
                self.set_notice(StatusKind::Error, err.to_string(), cx);
                return;
            }
        };
        match command {
            ExCommand::Write => self.save_active(window, cx),
            ExCommand::Quit => {
                if self.is_active_document_dirty() {
                    self.set_notice(
                        StatusKind::Warning,
                        "E37: No write since last change (add ! to override)".to_owned(),
                        cx,
                    );
                } else {
                    self.close_active_tab(window, cx);
                }
            }
            ExCommand::ForceQuit => self.close_active_tab(window, cx),
            ExCommand::WriteQuit => {
                let key = self.active_document_key();
                let has_path = key
                    .as_ref()
                    .and_then(|key| self.doc_states.get(key))
                    .is_some_and(|doc| doc.path.is_some());
                if !self.is_active_document_dirty() {
                    self.close_active_tab(window, cx);
                } else if has_path {
                    // Close only once the asynchronous save succeeds (a failure keeps the tab).
                    self.close_after_save = key;
                    self.save_active(window, cx);
                } else {
                    self.set_notice(
                        StatusKind::Warning,
                        "E32: No file name — save it first (Cmd+S), then :q".to_owned(),
                        cx,
                    );
                    self.save_active(window, cx);
                }
            }
            ExCommand::Split(axis) => self.split_active_pane(axis, window, cx),
            ExCommand::GoToLine(line) => {
                if let Some(editor) = self.active_editor().cloned() {
                    editor.update(cx, |editor, cx| editor.go_to_line_column(line, None, cx));
                }
            }
            ExCommand::GoToLineColumn(line, col) => {
                if let Some(editor) = self.active_editor().cloned() {
                    editor.update(cx, |editor, cx| {
                        editor.go_to_line_column(line, Some(col), cx);
                    });
                }
            }
            ExCommand::NoHighlight => self.clear_notice(cx),
            ExCommand::Only => {
                if !self.focus_tiling.is_focus_mode() {
                    self.toggle_focus_mode(FocusModeVariant::Zen, window, cx);
                }
            }
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let keystroke = &event.keystroke;
        let mods = &keystroke.modifiers;
        let key = keystroke.key.as_str();

        // Keys the keymap did not claim. macOS keeps the `Alt+1..7` tool window aliases, but
        // only while no editor accepts text there (`Option+digit` types characters).
        let text_editor_focused = self.active_editor().is_some_and(|editor| {
            let editor = editor.read(cx);
            editor.focus_handle().is_focused(window) && !editor.vim_owns_keys()
        });
        if mods.alt
            && !mods.platform
            && !mods.control
            && (!cfg!(target_os = "macos") || !text_editor_focused)
        {
            let tool = match key {
                "1" => Some(DockToolId::Project),
                "2" | "6" => Some(DockToolId::Database),
                "0" | "9" => Some(DockToolId::Commit),
                "3" => Some(DockToolId::DatabaseResults),
                "4" => Some(DockToolId::Run),
                "7" => Some(DockToolId::Structure),
                "f12" => Some(DockToolId::Terminal),
                "8" => Some(DockToolId::Tests),
                "5" => Some(DockToolId::Debug),
                _ => None,
            };
            if let Some(tool) = tool {
                self.toggle_tool(tool, window, cx);
                cx.stop_propagation();
                return;
            }
        }

        // `Cmd+\` / `Cmd+Shift+\`: split right / down (not part of the `JetBrains` preset).
        if mods.platform && !mods.alt && !mods.control && matches!(key, "\\" | "|") {
            let axis = if mods.shift {
                SplitAxis::Vertical
            } else {
                SplitAxis::Horizontal
            };
            self.split_active_pane(axis, window, cx);
            cx.stop_propagation();
            return;
        }

        if self.focus_handle.is_focused(window)
            && ((self.dock_layout.focused == FocusedRegion::ProjectDock
                && self.dock_layout.left_open == Some(DockToolId::Database)
                && self.handle_database_key(keystroke, window, cx))
                || (((self.dock_layout.focused == FocusedRegion::BottomPanel
                    && self.dock_layout.bottom_open == Some(DockToolId::DatabaseResults))
                    || (self.dock_layout.focused == FocusedRegion::EditorPane(self.active_pane)
                        && self.active_db_result_tab_query_id().is_some()))
                    && self.handle_db_grid_key(keystroke, window, cx)))
        {
            cx.stop_propagation();
            cx.notify();
            return;
        }

        if !self.focus_handle.is_focused(window) || mods.platform || mods.control || mods.alt {
            return;
        }
        let handled = match self.dock_layout.focused {
            FocusedRegion::ProjectDock => {
                self.handle_tree_key(key, keystroke.key_char.as_deref(), window, cx)
            }
            FocusedRegion::StructureDock => self.handle_structure_key(key, window, cx),
            FocusedRegion::BottomPanel => self.handle_bottom_key(key, window, cx),
            FocusedRegion::EditorPane(_) => false,
        };
        if handled {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn cycle_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.close_parameter_info(cx);
        if let Some(pane) = self.panes.get_mut(&self.active_pane) {
            if forward {
                pane.tabs.next_tab();
            } else {
                pane.tabs.prev_tab();
            }
        }
        self.set_active_pane(self.active_pane, cx);
        self.refresh_analysis(Duration::ZERO, cx);
        self.emit_save_session(cx);
        self.focus_active_editor(window, cx);
    }

    fn handle_tree_key(
        &mut self,
        key: &str,
        key_char: Option<&str>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let vim_nav = self.status_bar.vim_mode != VimModeBadge::Off
            && self.project_tree.filter_query().is_empty();
        match key {
            "up" => self.project_tree.move_selection_up(),
            "down" => self.project_tree.move_selection_down(),
            "k" if vim_nav => self.project_tree.move_selection_up(),
            "j" if vim_nav => self.project_tree.move_selection_down(),
            "left" => {
                self.project_tree.collapse_selected();
                self.emit_save_session(cx);
            }
            "right" => {
                self.project_tree.expand_selected();
                self.emit_save_session(cx);
            }
            "enter" => {
                if let Some(TreeActivation::OpenFile(path)) = self.project_tree.activate_selected()
                {
                    self.open_path(&path, None, window, cx);
                }
            }
            "backspace" => {
                self.project_tree.pop_filter_char();
            }
            "escape" => {
                if self.project_tree.filter_query().is_empty() {
                    self.focus_active_editor(window, cx);
                } else {
                    self.project_tree.set_filter("");
                }
            }
            _ => match key_char {
                Some(text) if !text.is_empty() && !text.chars().any(char::is_control) => {
                    for ch in text.chars() {
                        self.project_tree.push_filter_char(ch);
                    }
                }
                _ => return false,
            },
        }
        self.project_scroll
            .scroll_to_item(self.project_tree.selected_index(), ScrollStrategy::Top);
        true
    }

    fn handle_structure_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        match key {
            "up" | "k" => self.structure.select_prev(),
            "down" | "j" => self.structure.select_next(),
            "enter" => {
                let index = self.structure.selected_index();
                self.jump_to_symbol(index, window, cx);
            }
            "escape" => self.focus_active_editor(window, cx),
            _ => return false,
        }
        self.structure_scroll
            .scroll_to_item(self.structure.selected_index(), ScrollStrategy::Top);
        true
    }

    fn handle_bottom_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.dock_layout.bottom_open == Some(DockToolId::Tests) {
            match key {
                "up" | "k" => self.test_runner.move_selection(false),
                "down" | "j" => self.test_runner.move_selection(true),
                "enter" => {
                    if let Some(index) = self.test_runner.first_project_frame() {
                        self.handle_test_action(&TestRunnerAction::OpenFrame(index), window, cx);
                    }
                }
                "escape" => self.focus_active_editor(window, cx),
                _ => return false,
            }
            cx.notify();
            return true;
        }
        match key {
            "up" | "k" => self.bottom_panel.move_selection(false),
            "down" | "j" => self.bottom_panel.move_selection(true),
            "enter" => {
                let index = self.bottom_panel.selected_problem_index();
                self.jump_to_problem(index, window, cx);
            }
            "escape" => self.focus_active_editor(window, cx),
            _ => return false,
        }
        true
    }

    fn start_drag(
        &mut self,
        target: DragTarget,
        event: &MouseDownEvent,
        cx: &mut Context<'_, Self>,
    ) {
        let (start_mouse, start_value) = match target {
            DragTarget::ProjectSidebar => {
                (f32::from(event.position.x), self.project_sidebar_width_px)
            }
            DragTarget::LeftDock => (f32::from(event.position.x), self.dock_layout.left_width),
            DragTarget::RightDock => {
                let width = if self.terminal_panel_state.mode() == TerminalPanelMode::Split {
                    self.clamped_right_terminal_width_px()
                } else {
                    self.dock_layout.right_width
                };
                (f32::from(event.position.x), width)
            }
            DragTarget::BottomPanel => {
                (f32::from(event.position.y), self.dock_layout.bottom_height)
            }
            DragTarget::DbColumn { .. } => (f32::from(event.position.x), 0.0),
        };
        self.drag = Some(DragState {
            target,
            start_mouse,
            start_value,
        });
        cx.stop_propagation();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(drag) = self.drag else {
            return;
        };
        let x = f32::from(event.position.x);
        let y = f32::from(event.position.y);
        match drag.target {
            DragTarget::ProjectSidebar => {
                self.project_sidebar_width_px =
                    (drag.start_value + (x - drag.start_mouse)).clamp(160.0, 440.0);
            }
            DragTarget::LeftDock => self
                .dock_layout
                .set_left_width(drag.start_value + (x - drag.start_mouse)),
            DragTarget::RightDock => {
                let next = drag.start_value - (x - drag.start_mouse);
                if self.terminal_panel_state.mode() == TerminalPanelMode::Split {
                    self.set_right_terminal_width(next);
                } else {
                    self.dock_layout.set_right_width(next);
                }
            }
            DragTarget::BottomPanel => self
                .dock_layout
                .set_bottom_height(drag.start_value - (y - drag.start_mouse)),
            DragTarget::DbColumn { col_idx } => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.set_column_width(col_idx, drag.start_value + (x - drag.start_mouse));
                }
            }
        }
        cx.notify();
    }

    fn handle_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.drag.take().is_some() {
            cx.notify();
        }
    }

    // ---------------------------------------------------------------------------------------
    // Rendering
    // ---------------------------------------------------------------------------------------

    fn titlebar_run_label(&self) -> String {
        if let Some(LastRunTarget::RunConfig(idx)) = self.last_run
            && let Some(config) = self.run_configs.get(idx)
        {
            return config.name.clone();
        }
        let Some(root) = self.project.root() else {
            return "No Project".to_owned();
        };
        if let Some((cached_root, label)) = self.project_run_label.borrow().as_ref()
            && cached_root == root
        {
            return label.clone();
        }
        let override_tool = ProjectConfig::load_optional(root)
            .ok()
            .flatten()
            .and_then(|cfg| match cfg.build_tool? {
                ProjectBuildTool::Auto => None,
                ProjectBuildTool::Gradle => Some(BuildTool::Gradle),
                ProjectBuildTool::Maven => Some(BuildTool::Maven),
                ProjectBuildTool::Cargo => Some(BuildTool::Cargo),
            });
        let mut label = detect_run_label(root, override_tool);
        if matches!(label.as_str(), "Spring Boot" | "Application" | "Main Class")
            && let Some(class_name) = detect_jvm_main_class_name(root)
        {
            label = class_name;
        }
        if label.is_empty() {
            self.project.name().clone_into(&mut label);
        }
        *self.project_run_label.borrow_mut() = Some((root.to_path_buf(), label.clone()));
        label
    }

    fn is_any_run_active(&self) -> bool {
        self.active_project_run_id.is_some()
            || matches!(
                self.bottom_panel.build_status(),
                BuildRunStatus::Running { .. }
            )
            || self.test_runner.run().is_some_and(TestRun::is_running)
            || self.debugger.status().is_active()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders the 48 px Project & Tool Dock (#111215): upper 28 px stack tiles + labels + Add Project, lower 5-icon IntelliJ Islands Tool Stripe"
    )]
    fn render_project_rail(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let theme = cx.global::<KovaTheme>();
        let dock_bg = hsla_from_rgba(theme.surfaces().canvas);
        let island_bg = p.island;
        let island_border = p.border_island;
        let stripe_active_bg = p.active;
        let stripe_active_bar = p.tab_indicator;
        let status_green = hsla_from_rgba(theme.status().ready_running_connected_add);
        let status_red = hsla_from_rgba(theme.status().error_breakpoint_destruction_prod);
        let status_blue = hsla_from_rgba(theme.status().working_modified_active_tool);

        let project_tiles = self
            .project_rail
            .entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let is_hovered = self.project_rail.hovered_project == Some(idx);
                let tooltip_entry = entry.clone();
                let target_path = entry.root.clone();
                let ctx_root = entry.root.clone();
                let is_active = entry.is_active;
                let blocked_count = self
                    .blocked_queue
                    .items()
                    .iter()
                    .filter(|item| item.project_name == entry.name)
                    .count()
                    + self.project_terminal_attention_count(&entry.root, cx);
                let label_color = if is_active {
                    p.text_primary
                } else {
                    p.text_muted
                };
                let mut btn = div()
                    .id(("project-rail-tile", idx))
                    .relative()
                    .w_full()
                    .py(px(2.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(2.0))
                    .cursor_pointer()
                    .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                        let next = if *hovered {
                            Some(idx)
                        } else if this.project_rail.hovered_project == Some(idx) {
                            None
                        } else {
                            this.project_rail.hovered_project
                        };
                        if this.project_rail.hovered_project != next {
                            this.project_rail.hovered_project = next;
                            cx.notify();
                        }
                    }))
                    .tooltip(move |_window, cx| {
                        let tip = ProjectRailTooltip::new(&tooltip_entry, cx.global::<KovaTheme>());
                        cx.new(|_| tip).into()
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        if !is_active {
                            this.switch_project_from_rail(target_path.clone(), window, cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                            cx.stop_propagation();
                            this.project_rail_menu_bounds.set(None);
                            this.project_rail_context_menu = Some(ProjectRailContextMenu {
                                root: ctx_root.clone(),
                                is_active,
                                position: event.position,
                            });
                            cx.notify();
                        }),
                    );
                if is_active {
                    btn = btn.child(
                        div()
                            .absolute()
                            .left(px(0.0))
                            .top(px(10.0))
                            .w(px(3.0))
                            .h(px(22.0))
                            .rounded_r(px(2.0))
                            .bg(p.tab_indicator),
                    );
                }
                btn.child(render_project_tile_with_blocked(
                    entry,
                    is_hovered,
                    blocked_count,
                    theme,
                ))
                .child(
                    div()
                        .w(px(56.0))
                        .px(px(2.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_center()
                        .text_size(px(10.0))
                        .font_weight(if is_active {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(label_color)
                        .child(entry.name.clone()),
                )
            });

        let add_project_btn = div()
            .id("project-rail-add-project")
            .size(px(38.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.0))
            .bg(island_bg)
            .border_1()
            .border_color(island_border)
            .cursor_pointer()
            .hover(move |s| s.bg(p.hover).border_color(p.border_strong()))
            .on_click(cx.listener(|_this, _: &ClickEvent, window, cx| {
                window.defer(cx, |window, cx| {
                    window.dispatch_action(Box::new(crate::app_menu::OpenProject), cx);
                });
            }))
            .child(render_add_project_icon(p.text_secondary));

        let git_changed_count = self.pinned_changed_files.changed_count();
        let db_connected = self
            .db_explorer
            .sources()
            .iter()
            .any(|src| matches!(src.summary.status, ConnectionStatus::Connected { .. }));
        let run_active = self.is_any_run_active();
        let debug_suspended = self.debugger.status().is_suspended();

        let left_mode_buttons = LeftPanelMode::ALL.into_iter().map(|mode| {
            let tool = mode.tool();
            let is_active = self.dock_layout.active_left_mode() == Some(mode);
            let is_hovered = self.project_rail.hovered_mode == Some(mode);
            let icon_color = stripe_icon_color(
                is_active,
                is_hovered,
                p.text_primary,
                p.text_secondary,
                p.text_muted,
            );
            let mut item = div()
                .id(SharedString::from(format!("rail-mode-{}", mode.label())))
                .relative()
                .w(px(30.0))
                .h(px(28.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                    let next = if *hovered {
                        Some(mode)
                    } else if this.project_rail.hovered_mode == Some(mode) {
                        None
                    } else {
                        this.project_rail.hovered_mode
                    };
                    if this.project_rail.hovered_mode != next {
                        this.project_rail.hovered_mode = next;
                        cx.notify();
                    }
                }))
                .tooltip(move |_window, cx| {
                    let tooltip = ToolStripeTooltip::new(tool, cx.global::<KovaTheme>());
                    cx.new(|_| tooltip).into()
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.toggle_tool(tool, window, cx);
                }));
            if is_active {
                item = item.bg(stripe_active_bg).child(
                    div()
                        .absolute()
                        .left(px(0.0))
                        .top(px(5.0))
                        .w(px(STRIPE_INDICATOR_WIDTH_PX))
                        .h(px(18.0))
                        .rounded(px(1.25))
                        .bg(stripe_active_bar),
                );
            }
            item = item.child(render_tool_icon(tool, icon_color));
            if mode == LeftPanelMode::Git && git_changed_count > 0 {
                item = item.child(
                    div()
                        .absolute()
                        .right(px(0.0))
                        .top(px(0.0))
                        .min_w(px(12.0))
                        .h(px(12.0))
                        .px(px(2.5))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.0))
                        .bg(status_blue)
                        .text_size(px(8.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb_hex(0xFF_FF_FF))
                        .child(git_changed_count.to_string()),
                );
            }
            if mode == LeftPanelMode::Database && db_connected {
                item = item.child(
                    div()
                        .absolute()
                        .right(px(2.0))
                        .top(px(2.0))
                        .size(px(6.0))
                        .rounded(px(3.0))
                        .bg(status_green)
                        .border_1()
                        .border_color(island_bg),
                );
            }
            item
        });

        let bottom_drawer_buttons =
            ProjectRailModel::bottom_drawer_tools()
                .iter()
                .copied()
                .map(|tool| {
                    let is_active = self.dock_layout.bottom_open == Some(tool);
                    let is_hovered = self.project_rail.hovered_bottom_tool == Some(tool);
                    let icon_color = stripe_icon_color(
                        is_active,
                        is_hovered,
                        p.text_primary,
                        p.text_secondary,
                        p.text_muted,
                    );
                    let mut item = div()
                        .id(SharedString::from(format!(
                            "rail-bottom-{}",
                            tool.stripe_label()
                        )))
                        .relative()
                        .w(px(30.0))
                        .h(px(28.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                            let next = if *hovered {
                                Some(tool)
                            } else if this.project_rail.hovered_bottom_tool == Some(tool) {
                                None
                            } else {
                                this.project_rail.hovered_bottom_tool
                            };
                            if this.project_rail.hovered_bottom_tool != next {
                                this.project_rail.hovered_bottom_tool = next;
                                cx.notify();
                            }
                        }))
                        .tooltip(move |_window, cx| {
                            let tooltip = ToolStripeTooltip::new(tool, cx.global::<KovaTheme>());
                            cx.new(|_| tooltip).into()
                        })
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.toggle_tool(tool, window, cx);
                        }));
                    if is_active {
                        item = item.bg(stripe_active_bg).child(
                            div()
                                .absolute()
                                .left(px(0.0))
                                .top(px(5.0))
                                .w(px(STRIPE_INDICATOR_WIDTH_PX))
                                .h(px(18.0))
                                .rounded(px(1.25))
                                .bg(stripe_active_bar),
                        );
                    }
                    item = item.child(render_tool_icon(tool, icon_color));
                    if tool == DockToolId::Run && run_active {
                        item = item.child(
                            div()
                                .absolute()
                                .right(px(2.0))
                                .top(px(2.0))
                                .size(px(6.0))
                                .rounded(px(3.0))
                                .bg(status_green)
                                .border_1()
                                .border_color(island_bg),
                        );
                    }
                    if tool == DockToolId::Debug && debug_suspended {
                        item = item.child(
                            div()
                                .absolute()
                                .right(px(2.0))
                                .top(px(2.0))
                                .size(px(6.0))
                                .rounded(px(3.0))
                                .bg(status_red)
                                .border_1()
                                .border_color(island_bg),
                        );
                    }
                    item
                });

        let build_tool_button = self
            .build_tools
            .project()
            .map(|m| m.tool)
            .filter(|tool| {
                matches!(
                    tool,
                    kova_core::BuildToolKind::Maven | kova_core::BuildToolKind::Gradle
                )
            })
            .map(|kind| {
                let is_active = self.dock_layout.left_open == Some(DockToolId::BuildTools);
                let icon_color = if is_active {
                    p.text_primary
                } else {
                    p.text_secondary
                };
                let mut item = div()
                    .id("rail-mode-build-tools")
                    .relative()
                    .w(px(30.0))
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .tooltip(move |_window, cx| {
                        let tooltip = ToolStripeTooltip::new(
                            DockToolId::BuildTools,
                            cx.global::<KovaTheme>(),
                        );
                        cx.new(|_| tooltip).into()
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.toggle_build_tools_left_dock(window, cx);
                    }));
                if is_active {
                    item = item.bg(stripe_active_bg).child(
                        div()
                            .absolute()
                            .left(px(0.0))
                            .top(px(5.0))
                            .w(px(STRIPE_INDICATOR_WIDTH_PX))
                            .h(px(18.0))
                            .rounded(px(1.25))
                            .bg(stripe_active_bar),
                    );
                }
                item.child(render_build_tool_stripe_icon(kind, icon_color))
            });

        if !self.project_rail.sidebar_collapsed {
            let horizontal_tool_stripe = div()
                .w_full()
                .px(px(4.0))
                .py(px(4.0))
                .rounded(px(8.0))
                .bg(island_bg)
                .border_1()
                .border_color(island_border)
                .flex()
                .flex_row()
                .items_center()
                .justify_around()
                .gap(px(2.0))
                .children(left_mode_buttons)
                .children(build_tool_button)
                .child(div().w(px(1.0)).h(px(18.0)).mx(px(2.0)).bg(island_border))
                .children(bottom_drawer_buttons);
            return self.render_expanded_project_sidebar(p, horizontal_tool_stripe, cx);
        }

        let expand_icon =
            crate::dock::project_icons::vector_icon(14.0, 14.0, move |ox, oy, window| {
                crate::dock::project_icons::stroke_segments(
                    window,
                    1.35,
                    p.text_muted,
                    &[
                        &[(4.5, 3.5), (8.0, 7.0), (4.5, 10.5)],
                        &[(8.5, 3.5), (12.0, 7.0), (8.5, 10.5)],
                    ],
                    ox,
                    oy,
                );
            });
        let expand_sidebar_btn = div()
            .id("project-rail-expand-sidebar")
            .w(px(34.0))
            .h(px(24.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(p.hover))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.project_rail.toggle_sidebar_collapsed();
                cx.notify();
            }))
            .child(expand_icon);

        let tool_stripe_island = div()
            .w(px(44.0))
            .p(px(5.0))
            .rounded(px(10.0))
            .bg(island_bg)
            .border_1()
            .border_color(island_border)
            .flex()
            .flex_col()
            .items_center()
            .gap(px(3.0))
            .children(left_mode_buttons)
            .children(build_tool_button)
            .child(div().w(px(24.0)).h(px(1.0)).my(px(3.0)).bg(island_border))
            .children(bottom_drawer_buttons);

        div()
            .w(px(PROJECT_RAIL_WIDTH_PX))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .justify_between()
            .py(px(10.0))
            .bg(dock_bg)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.0))
                    .child(expand_sidebar_btn)
                    .children(project_tiles)
                    .child(add_project_btn),
            )
            .child(tool_stripe_island)
    }

    fn island(&self, region: FocusedRegion, p: Palette) -> Div {
        let focused = self.dock_layout.focused == region;
        div()
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(px(ISLAND_RADIUS_PX))
            .bg(p.island)
            .border_1()
            .border_color(if focused {
                p.border_strong()
            } else {
                p.border_island
            })
    }

    fn dock_header(title: &str, detail: String, p: Palette) -> Div {
        div()
            .h(px(DOCK_HEADER_HEIGHT_PX))
            .px(px(12.0))
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(p.border_subtle)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_primary)
                    .child(title.to_owned()),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(detail),
            )
    }

    fn splitter(
        id: &'static str,
        vertical: bool,
        target: DragTarget,
        gap: f32,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let base = div().id(id).flex_none();
        let base = if vertical {
            base.w(px(gap)).h_full().cursor_col_resize()
        } else {
            base.h(px(gap)).w_full().cursor_row_resize()
        };
        base.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                this.start_drag(target, event, cx);
            }),
        )
    }

    fn render_left_dock(&self, p: Palette, cx: &Context<'_, Self>) -> Option<AnyElement> {
        let tool = self.dock_layout.left_open?;
        let island = self
            .island(FocusedRegion::ProjectDock, p)
            .w(px(self.dock_layout.left_width))
            .h_full()
            .flex_none()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.focus_dock(FocusedRegion::ProjectDock, window, cx);
                }),
            );

        if tool == DockToolId::Commit {
            return Some(self.render_commit_dock(island, p, cx).into_any_element());
        }

        if tool == DockToolId::Database {
            return Some(
                self.render_database_dock(island.id("left-dock-database"), p, cx)
                    .into_any_element(),
            );
        }

        if tool == DockToolId::BuildTools {
            return Some(
                self.render_build_tools_dock(island.id("left-dock-build-tools"), p, cx)
                    .into_any_element(),
            );
        }

        Some(
            self.render_project_dock(island.id("left-dock-island"), p, cx)
                .into_any_element(),
        )
    }

    fn render_right_dock(&self, p: Palette, cx: &Context<'_, Self>) -> Option<AnyElement> {
        let tool = self.dock_layout.right_open?;
        if matches!(tool, DockToolId::Database | DockToolId::BuildTools) {
            return None;
        }
        let island = self
            .island(FocusedRegion::StructureDock, p)
            .w(px(self.dock_layout.right_width))
            .h_full()
            .flex_none()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.focus_dock(FocusedRegion::StructureDock, window, cx);
                }),
            );

        Some(
            island
                .child(Self::dock_header(
                    tool.title(),
                    format!("{} symbols", self.structure.items().len()),
                    p,
                ))
                .child(
                    uniform_list(
                        "structure-list",
                        self.structure.items().len(),
                        cx.processor(Self::render_structure_rows),
                    )
                    .track_scroll(self.structure_scroll.clone())
                    .flex_1()
                    .w_full()
                    .py(px(4.0)),
                )
                .into_any_element(),
        )
    }

    fn render_structure_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<Stateful<Div>> {
        let p = Palette::from_theme(cx.global::<KovaTheme>());
        let selected = self.structure.selected_index();
        let focused = self.dock_layout.focused == FocusedRegion::StructureDock;
        let items = self.structure.items();
        let end = range.end.min(items.len());
        let start = range.start.min(end);
        items
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(offset, item)| {
                let row = start + offset;
                let mut el = div()
                    .id(("structure-row", row))
                    .h(px(STRUCTURE_ROW_HEIGHT_PX))
                    .w_full()
                    .pl(px(8.0 + f32::from(item.depth) * PROJECT_INDENT_PX))
                    .pr(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(12.0))
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.jump_to_symbol(row, window, cx);
                    }));
                if row == selected && focused {
                    el = el.bg(p.active);
                }
                el = el
                    .child(
                        div()
                            .w(px(14.0))
                            .text_color(p.tab_indicator)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(kind_icon(item.kind_label)),
                    )
                    .child(div().text_color(p.text_primary).child(item.name.clone()));
                if item.is_entry_point {
                    el = el.child(div().text_color(p.run_icon).child("▶"));
                }
                el.child(
                    div()
                        .ml_auto()
                        .text_size(px(10.0))
                        .text_color(p.text_muted)
                        .child(format!(":{}", item.line)),
                )
            })
            .collect()
    }

    fn render_bottom_panel(&self, p: Palette, cx: &Context<'_, Self>) -> Option<Div> {
        let active = self
            .dock_layout
            .bottom_open
            .and_then(BottomTab::from_tool)?;
        let errors = self.bottom_panel.error_count();
        let warnings = self.bottom_panel.warning_count();

        let tabs = BottomTab::ALL.iter().map(|tab| {
            let tab = *tab;
            let is_active = tab == active;
            let mut el = div()
                .id(SharedString::from(format!("bottom-tab-{}", tab.title())))
                .h_full()
                .px(px(10.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(px(12.0))
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.show_bottom_tab(tab, window, cx);
                }));
            el = if is_active {
                el.text_color(p.text_primary)
                    .font_weight(FontWeight::SEMIBOLD)
                    .border_b_2()
                    .border_color(p.tab_indicator)
            } else {
                el.text_color(p.text_muted)
            };
            el = el.child(tab.title());
            if let Some(badge) = self.render_bottom_tab_badge(tab, errors, warnings, p) {
                el = el.child(badge);
            }
            el
        });

        let body = self.render_bottom_body(active, p, cx);

        Some(
            self.island(FocusedRegion::BottomPanel, p)
                .h(px(self.dock_layout.bottom_height))
                .w_full()
                .flex_none()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.focus_dock(FocusedRegion::BottomPanel, window, cx);
                    }),
                )
                .child(
                    div()
                        .h(px(BOTTOM_TAB_BAR_HEIGHT_PX))
                        .flex_none()
                        .px(px(4.0))
                        .flex()
                        .items_center()
                        .border_b_1()
                        .border_color(p.border_subtle)
                        .children(tabs),
                )
                .child(body),
        )
    }

    fn render_bottom_tab_badge(
        &self,
        tab: BottomTab,
        errors: usize,
        warnings: usize,
        p: Palette,
    ) -> Option<Div> {
        if tab == BottomTab::Tests
            && let Some(run) = self.test_runner.run()
        {
            let counts = run.counts();
            let (color, text) = if counts.failed > 0 {
                (p.error, counts.failed.to_string())
            } else if run.is_running() {
                (p.text_muted, "…".to_owned())
            } else {
                (rgb_hex(0x0059_A869), "✓".to_owned())
            };
            return Some(
                div()
                    .px(px(6.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(color)
                    .text_size(px(10.0))
                    .text_color(color)
                    .child(text),
            );
        }
        if tab == BottomTab::Problems && errors + warnings > 0 {
            let (variant_color, count) = if errors > 0 {
                (p.error, errors)
            } else {
                (p.warning, warnings)
            };
            return Some(
                div()
                    .px(px(6.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(variant_color)
                    .text_size(px(10.0))
                    .text_color(variant_color)
                    .child(count.to_string()),
            );
        }
        if tab == BottomTab::DatabaseResults {
            return self.render_db_results_badge(p);
        }
        None
    }

    fn render_bottom_body(
        &self,
        active: BottomTab,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        match active {
            BottomTab::Problems if self.bottom_panel.problems().is_empty() => {
                placeholder("No problems found in the active file.", p).into_any_element()
            }
            BottomTab::Problems => uniform_list(
                "problems-list",
                self.bottom_panel.grouped_rows().len(),
                cx.processor(Self::render_problem_rows),
            )
            .track_scroll(self.problems_scroll.clone())
            .flex_1()
            .w_full()
            .into_any_element(),
            BottomTab::Run => self.render_run_body(p, cx).into_any_element(),
            BottomTab::Tests => self.render_tests_body(p, cx),
            BottomTab::Debug => self.render_debug_body(p, cx),
            BottomTab::Terminal => match &self.terminal {
                Some((dock, _)) => div()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(dock.clone())
                    .into_any_element(),
                None => placeholder("Starting terminal…", p).into_any_element(),
            },
            BottomTab::DatabaseResults => self.render_db_results_body(cx),
        }
    }

    fn test_runner_colors(p: Palette) -> TestRunnerColors {
        TestRunnerColors::islands_dark(
            p.text_primary,
            p.text_secondary,
            p.text_muted,
            p.hover,
            p.active,
            p.border_subtle,
            p.warning,
        )
    }

    fn test_runner_handler(cx: &Context<'_, Self>) -> TestRunnerHandler {
        Rc::new(cx.listener(|this, action: &TestRunnerAction, window, cx| {
            this.handle_test_action(action, window, cx);
        }))
    }

    fn render_tests_body(&self, p: Palette, cx: &Context<'_, Self>) -> AnyElement {
        let colors = Self::test_runner_colors(p);
        let Some(run) = self.test_runner.run() else {
            return test_runner_panel::render_empty(colors).into_any_element();
        };
        let handler = Self::test_runner_handler(cx);
        let tree = uniform_list(
            "test-tree",
            run.rows().len(),
            cx.processor(Self::render_test_rows),
        )
        .track_scroll(self.tests_scroll.clone())
        .h_full()
        .w_full();
        div()
            .flex_1()
            .w_full()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(test_runner_panel::render_toolbar(
                &self.test_runner,
                colors,
                self.project.root().is_some(),
                &handler,
            ))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_row()
                    .child(div().w(relative(0.42)).h_full().child(tree))
                    .child(test_runner_panel::render_output(
                        &self.test_runner,
                        colors,
                        &handler,
                    )),
            )
            .into_any_element()
    }

    fn render_test_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<Stateful<Div>> {
        let p = Palette::from_theme(cx.global::<KovaTheme>());
        let handler = Self::test_runner_handler(cx);
        test_runner_panel::render_rows(
            &self.test_runner,
            range,
            Self::test_runner_colors(p),
            &handler,
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI layout for build status, run configs, and streaming log view"
    )]
    fn render_run_body(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let theme = cx.global::<KovaTheme>();
        let status_working = theme.status_color(StatusState::Working);
        let status_error = theme.status_color(StatusState::Error);
        let text_informational = hsla_from_rgba(theme.text().informational);
        let project_status = self
            .project_run_status
            .as_ref()
            .filter(|_| self.run_panel_shows_project);
        let (status_label, status_color) = match (project_status, self.bottom_panel.build_status())
        {
            (Some(ProjectRunStatus::Running { label }), _) => {
                (format!("{label}: running…"), status_working)
            }
            (Some(ProjectRunStatus::Finished { exit_code: Some(0) }), _) => {
                ("Finished (exit code 0)".to_owned(), p.run_icon)
            }
            (
                Some(ProjectRunStatus::Finished {
                    exit_code: Some(code),
                }),
                _,
            ) => (format!("Finished (exit code {code})"), status_error),
            (Some(ProjectRunStatus::Finished { exit_code: None }), _) => {
                ("Stopped".to_owned(), text_informational)
            }
            (None, status) => match status {
                BuildRunStatus::Idle => ("Idle".to_owned(), text_informational),
                BuildRunStatus::Running { label } => (format!("{label}…"), status_working),
                BuildRunStatus::Finished {
                    success: true,
                    duration_ms,
                } => (format!("Build succeeded ({duration_ms} ms)"), p.run_icon),
                BuildRunStatus::Finished {
                    success: false,
                    duration_ms,
                } => (format!("Build failed ({duration_ms} ms)"), status_error),
            },
        };
        let is_building = matches!(
            self.bottom_panel.build_status(),
            BuildRunStatus::Running { .. }
        );
        let problem_count = self.bottom_panel.problems().len();

        let mut status_bar = div()
            .h(px(26.0))
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(p.border_subtle)
            .text_size(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(p.input)
                            .text_color(status_color)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(status_label),
                    )
                    .child(
                        div()
                            .id("run-build-btn")
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                                this.build_project_action(cx);
                            }))
                            .child("Build (⌘F9)"),
                    ),
            );

        let mut right_actions = div().flex().items_center().gap(px(6.0));
        if let Some(badge_vm) = self.active_port_badge_view_model() {
            let (bg_rgb, border_rgb, fg_rgb) = badge_vm.variant.colors_rgb();
            let mut pill = div()
                .px(px(7.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .bg(rgb_hex(bg_rgb))
                .border_1()
                .border_color(rgb_hex(border_rgb))
                .text_size(px(11.0))
                .text_color(rgb_hex(fg_rgb))
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(badge_vm.label.clone());
            if badge_vm.can_open {
                pill = pill.child(
                    div()
                        .id("run-port-open-link")
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(p.hover)
                        .text_color(p.text_primary)
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.open_listening_service_action(cx);
                        }))
                        .child("↗ Open"),
                );
            }
            right_actions = right_actions.child(pill);
        }
        if problem_count > 0 {
            right_actions = right_actions.child(
                div()
                    .id("run-problems-link")
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .text_color(if self.bottom_panel.error_count() > 0 {
                        p.error
                    } else {
                        p.warning
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.dock_layout.bottom_open = Some(DockToolId::Problems);
                        this.dock_layout.focus(FocusedRegion::BottomPanel);
                        cx.notify();
                    }))
                    .child(format!("Problems ({problem_count})")),
            );
        }
        let flutter_run_active = self.active_project_run_id.is_some()
            && self
                .project
                .root()
                .is_some_and(|root| BuildSystemKind::detect(root) == BuildSystemKind::Flutter);
        if flutter_run_active {
            right_actions = right_actions.child(
                div()
                    .id("flutter-hot-reload-btn")
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .text_color(p.run_icon)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.hot_reload_flutter_action(cx);
                    }))
                    .child("↻ Hot Reload"),
            );
        }
        if is_building {
            right_actions = right_actions.child(
                div()
                    .id("run-stop-btn")
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .text_color(p.error)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.stop_active_run_action(cx);
                    }))
                    .child("■ Stop"),
            );
        }
        right_actions = right_actions.child(
            div()
                .id("run-clear-logs")
                .px(px(7.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .text_color(p.text_muted)
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.bottom_panel.clear_build_logs();
                    cx.notify();
                }))
                .child("Clear"),
        );
        status_bar = status_bar.child(right_actions);

        let configs_strip = div()
            .flex_none()
            .px(px(10.0))
            .py(px(4.0))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .border_b_1()
            .border_color(p.border_subtle)
            .text_size(px(11.5))
            .child(div().text_color(p.text_muted).child("Run Configs:"))
            .children(self.run_configs.iter().enumerate().map(|(index, config)| {
                div()
                    .id(("run-config", index))
                    .h(px(20.0))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .rounded(px(4.0))
                    .bg(p.input)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        this.run_configuration(index, cx);
                    }))
                    .child(div().text_color(p.run_icon).child("▶"))
                    .child(div().text_color(p.text_primary).child(config.name.clone()))
            }))
            .child(
                div()
                    .id("run-config-edit")
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .text_color(p.border_focus)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.edit_kova_toml(window, cx);
                    }))
                    .child("Edit kova.toml"),
            );

        let log_lines: Vec<AnyElement> =
            if self.bottom_panel.build_logs().is_empty() && self.bottom_panel.run_logs.is_empty() {
                vec![
                    div()
                        .text_size(px(12.0))
                        .text_color(p.text_muted)
                        .child("Press Cmd+F9 (or click the hammer icon) to build the project.")
                        .into_any_element(),
                ]
            } else if !self.bottom_panel.build_logs().is_empty() {
                self.bottom_panel
                    .build_logs()
                    .iter()
                    .enumerate()
                    .map(|(idx, line)| {
                        let color = match line.kind {
                            BuildLogKind::Stderr => p.error,
                            BuildLogKind::Success => p.run_icon,
                            BuildLogKind::Info => p.text_muted,
                            BuildLogKind::Stdout => p.text_secondary,
                        };
                        let row = div()
                            .id(("run-log-line", idx))
                            .w_full()
                            .text_size(px(12.5))
                            .font_family("JetBrains Mono")
                            .text_color(color);
                        if let Some((file, line_num, col_num)) = line.target.clone() {
                            row.cursor_pointer()
                                .hover(|s| s.bg(p.hover))
                                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                    this.open_path(
                                        Path::new(&file),
                                        Some((line_num, col_num)),
                                        window,
                                        cx,
                                    );
                                }))
                                .child(line.text.clone())
                                .into_any_element()
                        } else {
                            row.child(line.text.clone()).into_any_element()
                        }
                    })
                    .collect()
            } else {
                self.bottom_panel
                    .run_logs
                    .iter()
                    .enumerate()
                    .map(|(idx, line)| {
                        div()
                            .id(("run-legacy-line", idx))
                            .w_full()
                            .text_size(px(12.5))
                            .font_family("JetBrains Mono")
                            .text_color(p.text_secondary)
                            .child(line.clone())
                            .into_any_element()
                    })
                    .collect()
            };

        let mut body = div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(status_bar)
            .child(configs_strip);
        if let Some(err) = &self.run_configs_error {
            body = body.child(
                div()
                    .px(px(10.0))
                    .py(px(2.0))
                    .text_size(px(12.0))
                    .text_color(p.error)
                    .child(err.clone()),
            );
        }
        body.child(
            div()
                .id("run-output")
                .flex_1()
                .min_h(px(0.0))
                .px(px(10.0))
                .py(px(6.0))
                .overflow_y_scroll()
                .track_scroll(&self.run_scroll)
                .flex()
                .flex_col()
                .gap(px(2.0))
                .children(log_lines),
        )
    }

    fn hot_reload_flutter_action(&mut self, cx: &mut Context<'_, Self>) {
        if self.active_project_run_id.is_none()
            || self
                .project
                .root()
                .is_none_or(|root| BuildSystemKind::detect(root) != BuildSystemKind::Flutter)
        {
            return;
        }
        if let Some(sink) = &self.cancel_run_sink {
            sink(CancelRunRequest::new(
                self.active_worktree_id(),
                CancelRunKind::HotReload,
            ));
            self.bottom_panel.append_build_log(
                "Flutter hot reload requested.",
                BuildLogKind::Info,
                None,
            );
            self.dock_layout.bottom_open = Some(DockToolId::Run);
        }
        cx.notify();
    }

    /// Opens `kova.toml` in the editor, creating a minimal one first (explicit user action).
    fn edit_kova_toml(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root_owned() else {
            self.run_configs_error = Some("Open a project directory to edit kova.toml".to_owned());
            cx.notify();
            return;
        };
        let ensure = cx.background_executor().spawn(async move {
            if ProjectConfigDocument::load_optional(&root)
                .map_err(|e| e.to_string())?
                .is_none()
            {
                ProjectConfigDocument::empty()
                    .save_to_project(&root)
                    .map_err(|e| e.to_string())?;
            }
            Ok::<_, String>(())
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = ensure.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(()) => this.open_path(Path::new("kova.toml"), None, window, cx),
                Err(err) => {
                    this.run_configs_error = Some(err);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_problem_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<Stateful<Div>> {
        let p = Palette::from_theme(cx.global::<KovaTheme>());
        let selected = self.bottom_panel.selected_problem_index();
        let focused = self.dock_layout.focused == FocusedRegion::BottomPanel;
        let rows = self.bottom_panel.grouped_rows();
        let end = range.end.min(rows.len());
        let start = range.start.min(end);
        rows.get(start..end)
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(offset, row)| {
                let el = div()
                    .id(("problem-row", start + offset))
                    .h(px(22.0))
                    .w_full()
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(12.0));
                match row {
                    ProblemRow::FileHeader { file, count } => el
                        .text_color(p.text_primary)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(file_title(Path::new(file)))
                        .child(
                            div()
                                .text_color(p.text_muted)
                                .font_weight(FontWeight::NORMAL)
                                .child(format!("{count} problem(s) · {file}")),
                        ),
                    ProblemRow::Entry(index, entry) => {
                        let index = *index;
                        let (glyph, color) = match entry.severity {
                            ProblemSeverity::Error => ("●", p.error),
                            ProblemSeverity::Warning => ("▲", p.warning),
                        };
                        let mut el = el
                            .pl(px(24.0))
                            .hover(|s| s.bg(p.hover))
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.jump_to_problem(index, window, cx);
                            }))
                            .child(div().text_color(color).child(glyph))
                            .child(
                                div()
                                    .text_color(p.text_secondary)
                                    .child(entry.message.clone()),
                            )
                            .child(
                                div()
                                    .text_color(p.text_muted)
                                    .child(format!(":{}:{}", entry.line, entry.col)),
                            );
                        if index == selected && focused {
                            el = el.bg(p.active);
                        }
                        el
                    }
                }
            })
            .collect()
    }

    fn render_split(&self, node: &SplitTree, p: Palette, cx: &Context<'_, Self>) -> AnyElement {
        match node {
            SplitTree::Leaf(pane) => self.render_pane(*pane, p, cx).into_any_element(),
            SplitTree::Split {
                axis,
                ratio,
                left,
                right,
            } => {
                let ratio = SplitTree::clamp_ratio(*ratio);
                let first = div()
                    .flex()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .child(self.render_split(left, p, cx));
                let second = div()
                    .flex()
                    .flex_1()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .child(self.render_split(right, p, cx));
                let container = div()
                    .flex()
                    .flex_1()
                    .size_full()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .gap(px(self.focus_tiling.density().island_gap_px()));
                match axis {
                    SplitAxis::Horizontal => container
                        .flex_row()
                        .child(first.w(relative(ratio)).h_full())
                        .child(second.h_full()),
                    SplitAxis::Vertical => container
                        .flex_col()
                        .child(first.h(relative(ratio)).w_full())
                        .child(second.w_full()),
                }
                .into_any_element()
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders pane borders, tabs, optional Query Console header, and Markdown/editor views"
    )]
    fn render_pane(&self, pane_id: PaneId, p: Palette, cx: &Context<'_, Self>) -> Div {
        let is_active = pane_id == self.active_pane;
        let editor_focused = self.dock_layout.focused == FocusedRegion::EditorPane(pane_id);
        let editor_bg = hsla_from_rgba(cx.global::<KovaTheme>().surfaces().editor);
        let base = div()
            .flex_1()
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(px(ISLAND_RADIUS_PX))
            .bg(editor_bg)
            .border_1()
            .border_color(if is_active && editor_focused {
                p.border_strong()
            } else {
                p.border_island
            });

        let Some(pane) = self.panes.get(&pane_id) else {
            return base;
        };
        let tab_bar = self.render_tab_bar(pane_id, pane, p, cx);
        let active_tab = pane.tabs.active_tab();
        let active_tab_id = pane.tabs.active_tab_id();
        let active_console_pair = active_tab.and_then(|tab| {
            let path = tab.path.as_ref()?;
            let console = self.query_consoles.get(path)?;
            Some((path.clone(), console))
        });

        let row2_header: Option<Div> = if let (Some(tab_id), Some((console_path, console))) =
            (active_tab_id, active_console_pair.as_ref())
        {
            let console_path = console_path.clone();
            let read_only_override = self.console_read_only.contains(&console_path);
            Some(render_console_header(
                pane_id,
                tab_id,
                console,
                &self.db_explorer,
                read_only_override,
                cx.global::<KovaTheme>(),
                move |action, shell, _window, cx| {
                    shell.handle_console_header_action(&console_path, action, cx);
                },
                cx,
            ))
        } else if active_tab.is_some()
            && !active_tab_id.is_some_and(|tab_id| {
                pane.build_tools_tabs.contains(&tab_id)
                    || pane.db_result_tabs.contains_key(&tab_id)
                    || pane.image_views.contains_key(&tab_id)
            })
        {
            Some(self.render_editor_breadcrumbs_bar(pane_id, pane, p, cx))
        } else {
            None
        };

        let content: AnyElement =
            if active_tab_id.is_some_and(|tab_id| pane.build_tools_tabs.contains(&tab_id)) {
                self.render_build_tools_view(p, cx)
            } else if let Some(query_id) =
                active_tab_id.and_then(|tab_id| pane.db_result_tabs.get(&tab_id).copied())
            {
                self.render_db_result_editor_body(pane_id, query_id, cx)
            } else if let Some((tab_id, image_state)) =
                active_tab_id.and_then(|tab_id| pane.image_views.get(&tab_id).map(|s| (tab_id, s)))
            {
                Self::render_image_viewer(pane_id, tab_id, image_state, p, cx)
            } else if let Some(view) = Self::render_git_view(pane) {
                view
            } else {
                match (
                    pane.active_editor(),
                    pane.active_markdown_mode(),
                    pane.active_markdown_preview(),
                ) {
                    (Some(editor), Some(MarkdownViewMode::Split), Some(preview)) => div()
                        .flex_1()
                        .size_full()
                        .min_w(px(0.0))
                        .min_h(px(0.0))
                        .flex()
                        .flex_row()
                        .child(
                            div()
                                .w(relative(0.5))
                                .h_full()
                                .min_w(px(0.0))
                                .min_h(px(0.0))
                                .overflow_hidden()
                                .child(editor.clone()),
                        )
                        .child(div().w(px(1.0)).h_full().flex_none().bg(p.border_subtle))
                        .child(
                            div()
                                .flex_1()
                                .h_full()
                                .min_w(px(0.0))
                                .min_h(px(0.0))
                                .overflow_hidden()
                                .child(preview.clone()),
                        )
                        .into_any_element(),
                    (_, Some(MarkdownViewMode::Preview), Some(preview)) => div()
                        .flex_1()
                        .w_full()
                        .min_w(px(0.0))
                        .min_h(px(0.0))
                        .overflow_hidden()
                        .child(preview.clone())
                        .into_any_element(),
                    (Some(editor), _, _) => div()
                        .flex_1()
                        .w_full()
                        .min_w(px(0.0))
                        .min_h(px(0.0))
                        .child(editor.clone())
                        .into_any_element(),
                    (None, _, _) => Self::render_empty_editor_state(p).into_any_element(),
                }
            };

        base.child(tab_bar).children(row2_header).child(content)
    }

    /// Renders a centered, minimalist modern empty canvas with macOS shortcut keycaps.
    fn render_empty_editor_state(p: Palette) -> Div {
        let mark_color = p.text_muted.opacity(0.45);
        let emblem = crate::dock::project_icons::vector_icon(44.0, 44.0, move |ox, oy, window| {
            crate::dock::project_icons::paint_outlined_rounded_rect(
                window,
                (ox, oy),
                (4.0, 4.0, 36.0, 36.0),
                10.0,
                1.5,
                mark_color,
            );
            crate::dock::project_icons::stroke_segments(
                window,
                1.8,
                mark_color,
                &[
                    &[(16.0, 14.0), (16.0, 30.0)],
                    &[(27.5, 14.0), (18.0, 22.0), (27.5, 30.0)],
                ],
                ox,
                oy,
            );
        });
        let shortcut_row = |label: &'static str, keys: &'static [&'static str]| {
            let mut keycaps = div().flex().items_center().gap(px(4.0));
            for key in keys {
                keycaps = keycaps.child(
                    div()
                        .min_w(px(20.0))
                        .h(px(20.0))
                        .px(px(5.0))
                        .rounded(px(4.0))
                        .bg(p.island)
                        .border_1()
                        .border_color(p.border_strong())
                        .flex()
                        .items_center()
                        .justify_center()
                        .font_family("JetBrains Mono")
                        .text_size(px(10.5))
                        .text_color(p.text_secondary)
                        .child(*key),
                );
            }
            div()
                .w(px(260.0))
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(p.text_muted)
                        .child(label),
                )
                .child(keycaps)
        };
        div()
            .flex_1()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(18.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .child(emblem)
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_muted)
                            .child("Open a file or run a command to start"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(shortcut_row("Search Everywhere", &["⇧", "⇧"]))
                    .child(shortcut_row("Command Palette", &["⌘", "K"]))
                    .child(shortcut_row("Project Explorer", &["⌘", "1"]))
                    .child(shortcut_row("Database Explorer", &["⌘", "6"]))
                    .child(shortcut_row("New Worktree", &["⌘", "N"])),
            )
    }

    /// Renders one editor tab: language glyph, title, optional env badge and dirty `●` / close `×` badge.
    #[allow(
        clippy::too_many_lines,
        reason = "renders editor tab icon, env/RO badges, and hover-revealed vector close control"
    )]
    fn render_tab(
        &self,
        pane_id: PaneId,
        tab: &TabItem,
        is_tab_active: bool,
        compact: bool,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let tab_id = tab.id;
        let mut el = div()
            .id(SharedString::from(format!(
                "tab-{}-{}",
                pane_id.0, tab_id.0
            )))
            .group("editor-tab")
            .h_full()
            .flex_none()
            .px(px(11.0))
            .flex()
            .items_center()
            .gap(px(7.0))
            .text_size(px(12.0))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.select_tab(pane_id, tab_id, window, cx);
            }));
        el = if is_tab_active {
            el.bg(hsla_from_rgba(cx.global::<KovaTheme>().surfaces().editor))
                .text_color(p.text_primary)
                .font_weight(FontWeight::MEDIUM)
                .border_b_2()
                .border_color(p.tab_indicator)
        } else {
            el.text_color(p.text_muted)
                .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
        };
        if let Some(color) = tab
            .path
            .as_deref()
            .and_then(|path| self.tab_diagnostic_color(path, cx))
        {
            el = el.text_color(color);
        }
        let close_vector = render_small_close_icon(p.text_muted);
        let mut badge = div()
            .id(SharedString::from(format!(
                "tab-close-{}-{}",
                pane_id.0, tab_id.0
            )))
            .w(px(16.0))
            .h(px(16.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.close_tab(pane_id, tab_id, window, cx);
            }));
        badge = if tab.is_dirty {
            badge.child(div().size(px(6.0)).rounded(px(3.0)).bg(p.tab_indicator))
        } else if is_tab_active {
            badge.child(close_vector)
        } else {
            badge
                .opacity(0.0)
                .group_hover("editor-tab", |s| s.opacity(1.0))
                .child(close_vector)
        };
        let ro_badge = tab.is_read_only.then(|| {
            div()
                .px(px(4.0))
                .rounded(px(3.0))
                .bg(p.hover)
                .text_color(p.text_muted)
                .text_size(px(10.0))
                .child("RO")
        });
        let is_db_result_tab = self
            .panes
            .get(&pane_id)
            .is_some_and(|st| st.db_result_tabs.contains_key(&tab_id));
        let icon_palette = ProjectIconPalette::from_theme(cx.global::<KovaTheme>());
        let tab_icon_kind = if is_db_result_tab {
            FileIconKind::Sql
        } else {
            tab.path
                .as_deref()
                .and_then(|path| path.file_name().and_then(|name| name.to_str()))
                .map_or(FileIconKind::Generic, file_icon_kind_for)
        };
        let tab_icon = render_file_icon(tab_icon_kind, &icon_palette, false);
        let env_badge = tab
            .path
            .as_deref()
            .and_then(|path| self.query_consoles.get(path))
            .and_then(|console| console.source_id.as_deref())
            .and_then(|id| self.db_explorer.source_entry(&DataSourceId(id.to_owned())))
            .and_then(|entry| {
                let cp = ControlPalette::from_theme(cx.global::<KovaTheme>());
                render_env_badge(entry.summary.config.environment, &cp)
            });
        el.child(tab_icon)
            .child(tab.display_title(compact))
            .children(env_badge)
            .children(ro_badge)
            .child(badge)
    }

    fn render_markdown_mode_switcher(
        pane_id: PaneId,
        active_mode: MarkdownViewMode,
        active_tab_id: TabId,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let mut switcher = div()
            .h(px(22.0))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(1.0))
            .p(px(2.0))
            .rounded(px(5.0))
            .bg(p.input)
            .border_1()
            .border_color(p.border_subtle);
        for mode in MarkdownViewMode::ALL {
            let is_selected = mode == active_mode;
            let mut btn = div()
                .id(SharedString::from(format!(
                    "md-mode-{}-{}",
                    pane_id.0,
                    mode.label()
                )))
                .h_full()
                .px(px(7.0))
                .rounded(px(3.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.0))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.set_markdown_view_mode(pane_id, active_tab_id, mode, window, cx);
                }))
                .child(mode.label());
            btn = if is_selected {
                btn.bg(p.tab_active)
                    .text_color(p.text_primary)
                    .font_weight(FontWeight::SEMIBOLD)
            } else {
                btn.text_color(p.text_muted)
                    .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
            };
            switcher = switcher.child(btn);
        }
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.0))
            .child(switcher)
            .child(div().w(px(1.0)).h(px(14.0)).mx(px(2.0)).bg(p.border_subtle))
    }

    /// Toggles maximized mode for the center code editor (hiding left project tree & right terminal).
    pub fn toggle_editor_maximized(&mut self, cx: &mut Context<'_, Self>) {
        self.editor_maximized = !self.editor_maximized;
        if self.editor_maximized {
            self.terminal_panel_state.unmaximize_for_editor();
        }
        cx.notify();
    }

    /// Renders Row 1 of the editor header (`34 px`, `#232529`, `UI Spec §3 & §4.4`):
    /// flat open tabs on the left and the pinned compact Run/Debug widget on the right.
    #[allow(
        clippy::too_many_lines,
        reason = "renders editor tab strip, double-click spacer, Run/Debug widget, and maximize button"
    )]
    fn render_tab_bar(
        &self,
        pane_id: PaneId,
        pane: &PaneState,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let compact = pane.tabs.compact_titles();
        let active_tab = pane.tabs.active_tab_id();
        let tabs = pane
            .tabs
            .tabs()
            .iter()
            .filter(|tab| !self.is_database_studio_pane_tab(pane_id, tab.id, tab.path.as_deref()))
            .map(|tab| self.render_tab(pane_id, tab, active_tab == Some(tab.id), compact, p, cx));

        let run_widget =
            (pane_id == self.active_pane).then(|| self.render_tab_bar_run_widget(pane_id, p, cx));
        let is_maximized = self.editor_maximized;
        let icon_color = if is_maximized {
            p.text_primary
        } else {
            p.text_secondary
        };
        let maximize_icon =
            crate::dock::project_icons::vector_icon(14.0, 14.0, move |ox, oy, window| {
                if is_maximized {
                    crate::dock::project_icons::stroke_segments(
                        window,
                        1.5,
                        icon_color,
                        &[
                            &[(1.5, 12.5), (5.5, 8.5)],
                            &[(2.5, 8.5), (5.5, 8.5), (5.5, 11.5)],
                            &[(12.5, 1.5), (8.5, 5.5)],
                            &[(8.5, 2.5), (8.5, 5.5), (11.5, 5.5)],
                        ],
                        ox,
                        oy,
                    );
                } else {
                    crate::dock::project_icons::stroke_segments(
                        window,
                        1.5,
                        icon_color,
                        &[
                            &[(8.2, 5.8), (12.2, 1.8)],
                            &[(8.8, 1.8), (12.2, 1.8), (12.2, 5.2)],
                            &[(5.8, 8.2), (1.8, 12.2)],
                            &[(1.8, 8.8), (1.8, 12.2), (5.2, 12.2)],
                        ],
                        ox,
                        oy,
                    );
                }
            });
        let maximize_btn = div()
            .id(SharedString::from(format!(
                "editor-toggle-maximize-{}",
                pane_id.0
            )))
            .w(px(26.0))
            .h(px(24.0))
            .rounded(px(4.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(p.hover))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                cx.stop_propagation();
                this.toggle_editor_maximized(cx);
            }))
            .child(maximize_icon);

        let spacer = div()
            .id(SharedString::from(format!(
                "tab-strip-spacer-{}",
                pane_id.0
            )))
            .flex_1()
            .min_w(px(16.0))
            .h_full()
            .cursor_pointer()
            .on_click(cx.listener(|this, event: &ClickEvent, _window, cx| {
                if event.click_count() >= 2 {
                    cx.stop_propagation();
                    this.toggle_editor_maximized(cx);
                }
            }));

        div()
            .h(px(TAB_BAR_HEIGHT_PX))
            .w_full()
            .flex_none()
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_between()
            .bg(hsla_from_rgba(cx.global::<KovaTheme>().surfaces().island))
            .border_b_1()
            .border_color(p.border_subtle)
            .child(
                div()
                    .id(SharedString::from(format!("tab-strip-{}", pane_id.0)))
                    .h_full()
                    .flex()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_x_scroll()
                    .children(tabs)
                    .child(spacer),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(4.0))
                    .pr(px(8.0))
                    .children(run_widget)
                    .child(maximize_btn),
            )
    }

    fn editor_breadcrumb_text(&self, active_tab: Option<&TabItem>) -> String {
        let project_prefix = self
            .project_rail
            .active_entry()
            .map(|entry| entry.name.as_str())
            .or_else(|| {
                self.project
                    .root()
                    .and_then(|root| root.file_name())
                    .and_then(|name| name.to_str())
            });
        let raw_crumb = active_tab.and_then(|tab| tab.path.as_deref()).map_or_else(
            || active_tab.map_or_else(String::new, |tab| tab.title.clone()),
            breadcrumb_label,
        );
        match (project_prefix, raw_crumb.is_empty()) {
            (Some(proj), false) => format!("{proj} › {raw_crumb}"),
            (_, false) => raw_crumb,
            _ => String::new(),
        }
    }

    /// Renders Row 2 of the code editor header (`24 px`, `#1e1f22`):
    /// clean breadcrumbs (`project › src › ... › File.java`) on the left and only
    /// context-relevant switches (`[Code | Diff]` when the file has Git changes, or Markdown
    /// preview switcher for `.md` files) on the right.
    fn render_editor_breadcrumbs_bar(
        &self,
        pane_id: PaneId,
        pane: &PaneState,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let theme = cx.global::<KovaTheme>();
        let active_tab = pane.tabs.active_tab();
        let active_tab_id = pane.tabs.active_tab_id();
        let breadcrumbs = self.editor_breadcrumb_text(active_tab);

        let active_path = active_tab.and_then(|tab| tab.path.as_deref());
        let has_git_changes = active_path.is_some_and(|path| {
            let root = self.project.root();
            let rel = root.and_then(|r| path.strip_prefix(r).ok()).unwrap_or(path);
            self.pinned_changed_files
                .entries()
                .iter()
                .any(|entry| Path::new(&entry.path) == rel)
        });
        let show_code_diff = active_path.is_some()
            && (has_git_changes
                || self.active_document_mode() == kova_core::EditorDocumentMode::Diff);
        let code_diff_toggle = show_code_diff.then(|| self.render_code_diff_toggle(pane_id, p, cx));

        let md_switcher =
            pane.active_markdown_mode()
                .zip(active_tab_id)
                .map(|(active_mode, tab_id)| {
                    Self::render_markdown_mode_switcher(pane_id, active_mode, tab_id, p, cx)
                });

        div()
            .h(px(24.0))
            .w_full()
            .flex_none()
            .overflow_hidden()
            .px(px(10.0))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .bg(hsla_from_rgba(theme.surfaces().editor))
            .border_b_1()
            .border_color(p.border_subtle)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(breadcrumbs),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(5.0))
                    .children(code_diff_toggle)
                    .children(md_switcher),
            )
    }

    /// Builds the status-bar model for the active pane, tab, worktree context, cursor and
    /// focused island (`KOVA-113`).
    fn current_status(&self, cx: &Context<'_, Self>) -> StatusBarState {
        let active_tab = self
            .panes
            .get(&self.active_pane)
            .and_then(|pane| pane.tabs.active_tab());
        let (file, language) = active_tab.map_or_else(
            || ("—".to_owned(), "Text".to_owned()),
            |tab| (tab.title.clone(), tab.language_label.clone()),
        );
        let (_, doc_status_text) = self.document_status();
        let mut status = self.status_bar.clone();
        status.context.clone_from(&self.active_worktree);
        if status.worktree_path.is_none() {
            status.worktree_path = self.project.root_owned();
        }
        if let Some(active_wt) = &self.active_worktree
            && let Some(item) = self
                .worktree_bar
                .items()
                .iter()
                .find(|item| item.worktree_id == active_wt.worktree_id)
        {
            status.worktree_slot = item.accent;
        }
        status.port_state = StatusBarPortState::from_badge(self.active_port_badge.as_ref());
        status.file_save_status = doc_status_text;
        status.focused_region = self.dock_layout.focused;
        status.active_file = file;
        status.language_label = language;
        status.sleeping_projects = self.project_rail.sleeping_project_count();
        if let Some(entry) = self
            .project_rail
            .entries
            .iter()
            .find(|entry| entry.is_active)
        {
            status.project_health = entry.status;
            if status.active_project_ram_mb.is_none() {
                status.active_project_ram_mb = entry.ram_mb.map(u64::from);
            }
        }
        if status.config_toml_path.is_none() {
            status.config_toml_path = self
                .settings_source
                .as_ref()
                .map(|src| src.settings_path.clone());
        }
        if let Some(editor) = self.active_editor() {
            let editor = editor.read(cx);
            let (line, col) = editor.primary_cursor_position();
            status.cursor_line = line;
            status.cursor_col = col;
            status.cursor_count = editor.cursor_count();
            if self.vim_enabled {
                let vim = editor.vim_status();
                status.vim_mode = VimModeBadge::from_status(vim.as_ref());
                status.vim_sequence = vim.map(|v| v.pending).unwrap_or_default();
            }
        }
        if self.ex_line.is_some() {
            status.vim_mode = VimModeBadge::CommandLine;
        }
        if let Some(hint) = &self.chord_hint {
            status.vim_sequence.clone_from(hint);
        }
        status
    }

    /// Compact Ex / search prompt (`surfaces.input` with a `borders.focus` ring).
    fn render_ex_line(line: &ExCommandLine, p: Palette, cx: &Context<'_, Self>) -> Div {
        let theme = cx.global::<KovaTheme>();
        let (before, after) = line.split_at_cursor();
        div()
            .h(px(20.0))
            .min_w(px(260.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .rounded(px(4.0))
            .bg(hsla_from_rgba(theme.surfaces().input))
            .border_1()
            .border_color(p.border_focus)
            .text_color(p.text_primary)
            .font_family("JetBrains Mono")
            .child(format!("{}{before}", line.prefix()))
            .child(
                div()
                    .w(px(2.0))
                    .h(px(14.0))
                    .bg(hsla_from_rgba(theme.editor().cursor)),
            )
            .child(after.to_owned())
    }

    /// Active focus mode badge (`Focus` / `Zen`), omitted during normal layout.
    fn active_focus_mode_label(&self) -> Option<&'static str> {
        match self.focus_tiling.focus_variant() {
            Some(FocusModeVariant::HideDocks) => Some("Focus"),
            Some(FocusModeVariant::Zen) => Some("Zen"),
            None => None,
        }
    }

    /// Renders the Vim mode pill only when Vim mode is active (`NORMAL` / `INSERT` / `VISUAL` / `COMMAND`).
    fn vim_pill(status: &StatusBarState) -> Option<Div> {
        if status.vim_mode == VimModeBadge::Off {
            return None;
        }
        let (bg, border, fg) = status.vim_mode.variant().colors_rgb();
        Some(
            div()
                .h(px(18.0))
                .px(px(7.0))
                .flex()
                .items_center()
                .rounded(px(4.0))
                .bg(rgb_hex(bg))
                .border_1()
                .border_color(rgb_hex(border))
                .text_size(px(10.0))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb_hex(fg))
                .child(status.vim_mode.label()),
        )
    }

    /// Left part of the sleek status bar: optional Vim pill, worktree path accent,
    /// Git branch, borderless `Pull` action, active file, and non-idle notices.
    fn render_status_left(
        &self,
        status: &StatusBarState,
        vim_pill: Option<Div>,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let left = div()
            .flex()
            .flex_nowrap()
            .items_center()
            .gap(px(6.0))
            .min_w(px(0.0))
            .overflow_hidden()
            .children(vim_pill);
        if let Some(line) = &self.ex_line {
            return left.child(Self::render_ex_line(line, p, cx));
        }
        let (doc_status_kind, _) = self.document_status();
        let kind_color = |kind: StatusKind| match kind {
            StatusKind::Info => p.text_secondary,
            StatusKind::Warning => p.warning,
            StatusKind::Error => p.error,
        };
        let config_notice = self
            .config_notice
            .clone()
            .map(|(kind, text)| div().text_color(kind_color(kind)).child(text));
        let theme = cx.global::<KovaTheme>();
        let worktree_indicator = theme.worktree_indicator(status.worktree_slot.to_theme_slot());
        let worktree_path_el = status.format_worktree_path().map(|path_label| {
            div()
                .id("statusbar-worktree-path")
                .pl(px(6.0))
                .pr(px(4.0))
                .py(px(1.0))
                .border_l(px(f32::from(worktree_indicator.width_px)))
                .border_color(hsla_from_rgba(worktree_indicator.color))
                .rounded(px(2.0))
                .text_color(p.text_muted)
                .font_family("JetBrains Mono")
                .child(path_label)
        });
        let pull_label = status.pull_main_state.button_label();
        let file_save_label = status.format_file_save_label();
        let show_file_save = !matches!(doc_status_kind, StatusKind::Info)
            || (!file_save_label.is_empty() && !file_save_label.ends_with("Ready"));
        let active_file_el = (!status.active_file.is_empty() && status.active_file != "No file")
            .then(|| {
                div()
                    .px(px(4.0))
                    .text_color(p.text_secondary)
                    .child(status.active_file.clone())
            });
        let branch_icon = render_status_branch_icon(p.text_muted);
        left.children(worktree_path_el)
            .child(
                div()
                    .id("statusbar-git-branch")
                    .h(px(20.0))
                    .px(px(6.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .hover(move |style| style.bg(p.hover).text_color(p.text_primary))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.toggle_branches_popup(window, cx);
                    }))
                    .child(branch_icon)
                    .child(status.git_branch.clone()),
            )
            .child(
                div()
                    .id("statusbar-pull-main")
                    .h(px(20.0))
                    .px(px(6.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .text_color(p.text_muted)
                    .cursor_pointer()
                    .hover(move |style| style.bg(p.hover).text_color(p.text_primary))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.pull_main_from_status_bar(cx);
                    }))
                    .child(pull_label),
            )
            .children(active_file_el)
            .children(show_file_save.then(|| {
                div()
                    .id("statusbar-file-save")
                    .px(px(4.0))
                    .text_color(kind_color(doc_status_kind))
                    .child(file_save_label)
            }))
            .children(config_notice)
    }

    /// Renders a subtle flat status indicator with a colored dot (only shown when active).
    fn status_dot_item(
        id: &'static str,
        label: String,
        variant: BadgeVariant,
        p: Palette,
    ) -> Stateful<Div> {
        let (_, _, fg) = variant.colors_rgb();
        div()
            .id(id)
            .h(px(20.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .gap(px(5.0))
            .rounded(px(4.0))
            .text_size(px(11.0))
            .text_color(p.text_secondary)
            .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
            .child(div().size(px(6.0)).rounded(px(3.0)).bg(rgb_hex(fg)))
            .child(label)
    }

    fn render_status_right(
        &self,
        status: &StatusBarState,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let port_item = (!matches!(status.port_state, StatusBarPortState::None)).then(|| {
            Self::status_dot_item(
                "statusbar-port",
                status.format_port_label(),
                status.port_state.badge_variant(),
                p,
            )
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    this.ports_popover_open = !this.ports_popover_open;
                    if !this.ports_popover_open {
                        this.ports_popover_bounds.set(None);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
        });
        let lsp_item =
            (!matches!(status.lsp_status.state, crate::LspStatusIndicator::None)).then(|| {
                Self::status_dot_item(
                    "statusbar-lsp",
                    status.format_lsp_label(),
                    status.lsp_status.state.badge_variant(),
                    p,
                )
            });
        let focus_badge = self.active_focus_mode_label().map(|label| {
            div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(p.active)
                .text_size(px(10.5))
                .text_color(p.text_primary)
                .child(label)
        });
        let vim_seq = (!status.vim_sequence.is_empty()).then(|| {
            div()
                .font_family("JetBrains Mono")
                .text_color(p.text_secondary)
                .child(status.vim_sequence.clone())
        });

        div()
            .flex()
            .flex_nowrap()
            .items_center()
            .gap(px(8.0))
            .flex_none()
            .children(vim_seq)
            .children(port_item)
            .children(lsp_item)
            .children(focus_badge)
            .child(
                div()
                    .font_family("JetBrains Mono")
                    .text_size(px(10.5))
                    .text_color(p.text_secondary)
                    .child(status.format_cursor_position()),
            )
            .child(
                div()
                    .text_color(p.text_muted)
                    .child(status.language_label.clone()),
            )
            .child(
                div()
                    .id("statusbar-config-toml")
                    .h(px(20.0))
                    .px(px(6.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .text_color(p.text_muted)
                    .cursor_pointer()
                    .hover(move |style| style.bg(p.hover).text_color(p.text_primary))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.open_config_toml_from_status_bar(window, cx);
                    }))
                    .child("config.toml"),
            )
    }

    fn render_statusbar(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let status = self.current_status(cx);
        let vim_pill = Self::vim_pill(&status);

        div()
            .h(px(STATUSBAR_HEIGHT_PX))
            .w_full()
            .flex_none()
            .px(px(10.0))
            .flex()
            .flex_nowrap()
            .items_center()
            .justify_between()
            .overflow_hidden()
            .rounded(px(STATUSBAR_RADIUS_PX))
            .border_t_1()
            .border_color(p.border_subtle)
            .bg(hsla_from_rgba(
                cx.global::<KovaTheme>().surfaces().statusbar,
            ))
            .text_size(px(11.0))
            .child(self.render_status_left(&status, vim_pill, p, cx))
            .child(self.render_status_right(&status, p, cx))
    }

    /// `.http` response island split to the right of the editor area while an `.http` tab
    /// is active (`KOVA-042`).
    fn render_http_panel(&self, p: Palette) -> Option<Div> {
        let panel = self
            .http_panel
            .as_ref()
            .filter(|_| self.active_tab_is_http())?;
        Some(
            div()
                .flex_1()
                .h_full()
                .min_w(px(0.0))
                .overflow_hidden()
                .rounded(px(ISLAND_RADIUS_PX))
                .border_1()
                .border_color(p.border_island)
                .child(panel.clone()),
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "composes left rail, Database Studio mode or Code split workspace, bottom dock, and right terminal"
    )]
    fn render_workspace(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let gap = self.focus_tiling.density().island_gap_px();
        let stripes = !self.focus_tiling.hides_stripes();
        let mut center = div()
            .flex_1()
            .flex_shrink()
            .h_full()
            .min_w(px(320.0))
            .min_h(px(0.0))
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .flex()
                    .gap(px(gap))
                    .child(self.render_split(&self.split_tree, p, cx))
                    .children(self.render_http_panel(p)),
            );
        if let Some(bottom) = self.render_bottom_panel(p, cx) {
            center = center
                .child(Self::splitter(
                    "bottom-splitter",
                    false,
                    DragTarget::BottomPanel,
                    gap,
                    cx,
                ))
                .child(bottom);
        }

        let mut row = div()
            .flex_1()
            .w_full()
            .min_h(px(0.0))
            .min_w(px(0.0))
            .overflow_hidden()
            .flex()
            .flex_row();
        if stripes {
            row = row.child(self.render_project_rail(p, cx));
            if self.project_rail.sidebar_collapsed {
                row = row.child(div().w(px(gap)).flex_none());
            } else {
                row = row.child(Self::splitter(
                    "project-sidebar-splitter",
                    true,
                    DragTarget::ProjectSidebar,
                    gap.max(5.0),
                    cx,
                ));
            }
        }
        let terminal_maximized = self.terminal_panel_state.mode() == TerminalPanelMode::Maximized;
        let editor_maximized = self.editor_maximized && !terminal_maximized;
        if self.is_database_studio_active() {
            if self.db_studio_active_source.is_some()
                && let Some(left) = self.render_left_dock(p, cx)
            {
                row = row.child(left).child(Self::splitter(
                    "left-splitter",
                    true,
                    DragTarget::LeftDock,
                    gap,
                    cx,
                ));
            }
            return row.child(self.render_database_studio_island(p, cx));
        }
        if !terminal_maximized
            && !editor_maximized
            && let Some(left) = self.render_left_dock(p, cx)
        {
            row = row.child(left).child(Self::splitter(
                "left-splitter",
                true,
                DragTarget::LeftDock,
                gap,
                cx,
            ));
        }
        if terminal_maximized {
            if let Some(right) = self.render_mini_herdr_panel(p, cx) {
                row = row.child(right);
            }
        } else {
            row = row.child(center);
            if !editor_maximized {
                let right_panel = self
                    .render_mini_herdr_panel(p, cx)
                    .or_else(|| self.render_right_dock(p, cx));
                if let Some(right) = right_panel {
                    row = row
                        .child(Self::splitter(
                            "right-splitter",
                            true,
                            DragTarget::RightDock,
                            gap,
                            cx,
                        ))
                        .child(right);
                }
            }
        }
        row
    }
}

impl Render for WorkspaceShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        if !self.first_frame_scheduled {
            self.first_frame_scheduled = true;
            cx.defer_in(window, Self::complete_first_frame);
        }
        if let Some(byte) = self.queued_go_to_definition_byte.take() {
            self.go_to_definition_at(Some(byte), window, cx);
        }

        let title = self.active_window_title();
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }

        if self.terminal.is_none() && self.dock_layout.bottom_open == Some(DockToolId::Terminal) {
            self.ensure_terminal(window, cx);
        }
        if self.terminal_panel_state.is_open() && self.project.root_owned().is_some() {
            self.ensure_worktree_terminal(window, cx);
        }

        let viewport = window.viewport_size();
        self.viewport_px = (f32::from(viewport.width), f32::from(viewport.height));
        let density = self.focus_tiling.density();
        let p = Palette::from_theme(cx.global::<KovaTheme>());

        let settings_overlay = if self.settings_open {
            self.settings_view
                .as_ref()
                .map(|view| view.render(cx.global::<KovaTheme>(), self.viewport_px, cx))
        } else {
            None
        };
        let mut workspace = div()
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .overflow_hidden()
            .flex()
            .flex_col()
            .px(px(density.outer_margin_px()))
            .pt(px(density.island_gap_px()))
            .pb(px(density.island_gap_px()))
            .gap(px(density.island_gap_px()));
        if let Some(banner) = self.render_update_banner_view(cx) {
            workspace = workspace.child(banner);
        }
        workspace = workspace.child(self.render_workspace(p, cx));

        let mut root = div()
            .relative()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .font_family("Inter")
            .text_size(px(12.0))
            .bg(hsla_from_rgba(cx.global::<KovaTheme>().surfaces().canvas))
            .text_color(p.text_primary)
            .key_context(WORKSPACE_KEY_CONTEXT)
            .on_action(cx.listener(Self::save_action))
            .on_action(cx.listener(Self::toggle_commit_panel_action))
            .on_action(cx.listener(Self::toggle_branches_popup_action))
            .on_action(cx.listener(Self::close_tab_action))
            .on_action(cx.listener(Self::open_settings_action))
            .on_action(cx.listener(Self::check_for_updates_action))
            .on_action(cx.listener(Self::search_everywhere_action))
            .on_action(cx.listener(Self::command_palette_action))
            .on_action(cx.listener(Self::toggle_project_tree_action))
            .on_action(cx.listener(Self::toggle_terminal_action))
            .on_action(cx.listener(Self::toggle_git_action))
            .on_action(cx.listener(Self::toggle_focus_mode_action))
            .on_action(cx.listener(Self::build_project_menu_action))
            .on_action(cx.listener(Self::open_build_tools_menu_action))
            .on_action(cx.listener(Self::run_last_menu_action))
            .on_action(cx.listener(Self::run_context_menu_action))
            .on_action(cx.listener(Self::run_all_tests_menu_action))
            .on_action(cx.listener(Self::stop_run_menu_action))
            .on_action(cx.listener(Self::new_task_worktree_action))
            .on_action(cx.listener(Self::open_blocked_queue_action))
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(Self::handle_key_capture))
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_modifiers_changed(cx.listener(Self::handle_modifiers_changed))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            .on_scroll_wheel(cx.listener(|this, _, _, cx| {
                this.close_context_menu(cx);
            }))
            .capture_any_mouse_down(cx.listener(Self::handle_capture_any_mouse_down))
            .child(self.render_worktree_bar(p, cx))
            .child(workspace);
        if self.show_status_bar {
            root = root.child(self.render_statusbar(p, cx));
        }
        self.attach_overlays(root, p, settings_overlay, cx)
    }
}

impl WorkspaceShell {
    fn handle_capture_any_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.handle_context_menu_outside_click(event, cx);
        self.handle_project_dropdown_outside_click(event, cx);
        self.handle_completion_outside_click(event, window, cx);
        self.handle_quick_fix_outside_click(event, window, cx);
        self.handle_refactor_outside_click(event, cx);
        self.handle_hover_doc_outside_click(event, cx);
        self.handle_parameter_info_outside_click(event, cx);
        self.handle_project_overlay_outside_click(event, window, cx);
        self.handle_worktree_bar_outside_click(event, cx);
        if self.project_rail_context_menu.is_some() {
            let inside = self
                .project_rail_menu_bounds
                .get()
                .is_some_and(|b| b.contains(&event.position));
            if !inside {
                self.project_rail_context_menu = None;
                self.project_rail_menu_bounds.set(None);
                cx.notify();
            }
        }
        if self.sidebar_worktree_context_menu.is_some() {
            let inside = self
                .sidebar_worktree_menu_bounds
                .get()
                .is_some_and(|b| b.contains(&event.position));
            if !inside {
                self.sidebar_worktree_context_menu = None;
                self.sidebar_worktree_menu_bounds.set(None);
                cx.notify();
            }
        }
        if self.tab_bar_run_widget.is_dropdown_open() {
            let inside = self
                .run_config_menu_bounds
                .get()
                .is_some_and(|b| b.contains(&event.position))
                || self
                    .run_config_btn_bounds
                    .get()
                    .is_some_and(|b| b.contains(&event.position));
            if !inside {
                self.close_tab_bar_run_dropdown();
                cx.notify();
            }
        }
        if self.ports_popover_open {
            let inside = self
                .ports_popover_bounds
                .get()
                .is_some_and(|b| b.contains(&event.position));
            if !inside {
                self.ports_popover_open = false;
                self.ports_popover_bounds.set(None);
                cx.notify();
            }
        }
    }

    /// Returns a live workspace state snapshot for local IPC (`kova status`, `kova mcp`) (`KOVA-142`).
    #[must_use]
    pub fn ipc_workspace_state(&self, cx: &Context<'_, Self>) -> IpcWorkspaceState {
        let active_project_root = self.project.root_owned();
        let active_project = active_project_root
            .as_ref()
            .map(|_| self.project.name().to_owned());
        let active_worktree_branch =
            (!self.status_bar.git_branch.is_empty()).then(|| self.status_bar.git_branch.clone());
        let active_file = self.active_document_key();
        let open_tabs = self
            .panes
            .get(&self.active_pane)
            .map(|pane| {
                pane.tabs
                    .tabs()
                    .iter()
                    .filter_map(|tab| tab.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        let open_projects = self
            .project_rail
            .entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        let modules = self
            .workspace_modules
            .iter()
            .map(|m| m.name.clone())
            .collect();
        let blocked_count = self.blocked_queue.items().len()
            + self
                .project_rail
                .entries
                .iter()
                .map(|entry| self.project_terminal_attention_count(&entry.root, cx))
                .sum::<usize>();
        IpcWorkspaceState {
            active_project,
            active_project_root,
            active_worktree_branch,
            active_file,
            open_tabs,
            open_projects,
            modules,
            is_running: self.is_any_run_active(),
            blocked_count,
        }
    }

    /// Opens a file or directory in the running window on behalf of an IPC request (`KOVA-143`).
    pub fn ipc_open_path(
        &mut self,
        path: &Path,
        line: Option<usize>,
        column: Option<usize>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> String {
        window.activate_window();
        if path.is_dir() {
            self.switch_project_from_rail(path.to_path_buf(), window, cx);
            return format!("Switched to project {}", path.display());
        }
        let relative = self
            .project
            .root()
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path);
        let jump = line.map(|l| {
            (
                l.saturating_sub(1),
                column.map_or(0, |c| c.saturating_sub(1)),
            )
        });
        self.open_path(relative, jump, window, cx);
        format!("Opened {}", relative.display())
    }

    /// Opens the Git diff view for `path` (or the active file) on behalf of an IPC request (`KOVA-143`).
    pub fn ipc_open_diff(
        &mut self,
        path: Option<&Path>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> String {
        window.activate_window();
        let target = if let Some(p) = path {
            let rel = self
                .project
                .root()
                .and_then(|root| p.strip_prefix(root).ok())
                .unwrap_or(p);
            Some(rel.to_string_lossy().into_owned())
        } else {
            self.active_document_key()
                .map(|p| p.to_string_lossy().into_owned())
        };
        if let Some(rel) = target {
            self.open_diff_view(
                crate::DiffSource::LocalChanges { path: rel.clone() },
                window,
                cx,
            );
            format!("Opened diff for {rel}")
        } else {
            self.dock_layout.left_open = Some(DockToolId::Commit);
            cx.notify();
            "Opened Git panel".to_owned()
        }
    }

    /// Raises an explicit agent attention alert from `kova notify` or MCP (`KOVA-142`, `KOVA-143`).
    pub fn ipc_notify_attention(
        &mut self,
        message: &str,
        project_root: Option<&Path>,
        worktree_id: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        let project_name = project_root
            .and_then(|root| {
                self.project_rail
                    .entries
                    .iter()
                    .find(|e| e.root == root || root.starts_with(&e.root))
                    .map(|e| e.name.clone())
                    .or_else(|| root.file_name().and_then(|n| n.to_str()).map(str::to_owned))
            })
            .unwrap_or_else(|| self.project.name().to_owned());
        let branch = if self.status_bar.git_branch.is_empty() {
            "main".to_owned()
        } else {
            self.status_bar.git_branch.clone()
        };
        let target_root = project_root
            .or_else(|| self.canonical_project_root())
            .or_else(|| self.project.root());
        let resolved_ids = target_root.and_then(|r| {
            let paths = kova_config::KovaPaths::resolve().ok()?;
            let pid = kova_core::ProjectId::from_root(r, &paths).ok()?;
            let wid = kova_core::WorktreeId::from_root(r, &paths)
                .ok()
                .or_else(|| self.active_worktree_id())?;
            Some((pid, wid))
        });
        if let Some((project_id, wt_id)) = resolved_ids {
            let session_id = format!(
                "ipc-notify-{}",
                worktree_id.unwrap_or_else(|| wt_id.as_str())
            );
            let item = BlockedQueueItem {
                project_id,
                project_name,
                worktree_id: wt_id,
                worktree_branch: branch,
                session_id,
                agent_name: "CLI Hook".to_owned(),
                reason_badge: "NOTIFY".to_owned(),
                summary: message.to_owned(),
                since: Some("now".to_owned()),
            };
            self.blocked_queue.push_item(item);
        }
        self.set_notice(StatusKind::Info, format!("Agent: {message}"), cx);
        cx.notify();
    }

    /// Returns current diagnostics from the bottom Problems panel, optionally filtered by file (`KOVA-144`, `KOVA-147`).
    #[must_use]
    pub fn ipc_diagnostics(&self, file_filter: Option<&str>) -> Vec<IpcDiagnosticItem> {
        self.bottom_panel
            .problems()
            .iter()
            .filter(|entry| file_filter.is_none_or(|f| entry.file.contains(f)))
            .map(|entry| IpcDiagnosticItem {
                file: entry.file.clone(),
                line: entry.line,
                col: entry.col,
                severity: match entry.severity {
                    ProblemSeverity::Error => "error",
                    ProblemSeverity::Warning => "warning",
                },
                message: entry.message.clone(),
            })
            .collect()
    }

    /// Returns the last `tail` lines from the Run/Build output panel (`KOVA-144`, `KOVA-147`).
    #[must_use]
    pub fn ipc_run_logs(&self, tail: usize, only_errors: bool) -> Vec<String> {
        let limit = tail.clamp(1, 2000);
        let build_logs = self.bottom_panel.build_logs();
        let mut lines: Vec<String> = if build_logs.is_empty() {
            self.bottom_panel
                .run_logs
                .iter()
                .filter(|text| {
                    !only_errors
                        || text.to_ascii_lowercase().contains("error")
                        || text.to_ascii_lowercase().contains("exception")
                })
                .cloned()
                .collect()
        } else {
            build_logs
                .iter()
                .filter(|line| {
                    !only_errors
                        || matches!(line.kind, BuildLogKind::Stderr)
                        || line.text.to_ascii_lowercase().contains("error")
                        || line.text.to_ascii_lowercase().contains("exception")
                })
                .map(|line| line.text.clone())
                .collect()
        };
        if lines.len() > limit {
            lines = lines.split_off(lines.len() - limit);
        }
        lines
    }

    /// Runs a named (or default) Run Configuration from IPC (`KOVA-144`, `KOVA-147`).
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is specified and no matching run configuration exists.
    pub fn ipc_run_config(
        &mut self,
        name: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        if let Some(query) = name.map(str::trim).filter(|q| !q.is_empty()) {
            let lower = query.to_ascii_lowercase();
            let idx = self
                .run_configs
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(query))
                .or_else(|| {
                    self.run_configs
                        .iter()
                        .position(|c| c.name.to_ascii_lowercase().contains(&lower))
                })
                .ok_or_else(|| {
                    let available: Vec<&str> =
                        self.run_configs.iter().map(|c| c.name.as_str()).collect();
                    format!(
                        "No run configuration matching '{query}'. Available: {}",
                        if available.is_empty() {
                            "(none)".to_owned()
                        } else {
                            available.join(", ")
                        }
                    )
                })?;
            let config_name = self.run_configs[idx].name.clone();
            self.run_configuration(idx, cx);
            self.sync_tab_bar_run_widget();
            Ok(format!("Started run configuration '{config_name}'"))
        } else {
            self.run_last_action(cx);
            self.sync_tab_bar_run_widget();
            Ok("Started default run configuration".to_owned())
        }
    }

    /// Lists worktrees currently loaded for the active project (`KOVA-147`).
    #[must_use]
    pub fn ipc_worktrees(&self) -> Vec<IpcWorktreeItem> {
        let active_id = self.active_worktree_id();
        self.worktree_bar
            .items()
            .iter()
            .map(|item| IpcWorktreeItem {
                branch: item.branch.clone(),
                is_main_base: item.is_main_base,
                changed_count: item.changed_count,
                is_active: active_id.as_ref() == Some(&item.worktree_id),
            })
            .collect()
    }

    /// Switches the active project to the worktree matching `branch` (`KOVA-147`).
    ///
    /// # Errors
    ///
    /// Returns an error if no worktree matches `branch`.
    pub fn ipc_switch_worktree(
        &mut self,
        branch: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        let query = branch.trim();
        let target = self
            .worktree_bar
            .items()
            .iter()
            .find(|item| item.branch.eq_ignore_ascii_case(query))
            .or_else(|| {
                let lower = query.to_ascii_lowercase();
                self.worktree_bar
                    .items()
                    .iter()
                    .find(|item| item.branch.to_ascii_lowercase().contains(&lower))
            })
            .cloned()
            .ok_or_else(|| format!("No worktree matching '{query}' in the active project"))?;
        self.emit_worktree_command(WorktreeHostCommand::SelectWorktree {
            project_id: target.project_id,
            worktree_id: target.worktree_id,
        });
        cx.notify();
        Ok(format!("Switched to worktree '{}'", target.branch))
    }

    /// Lists available Run Configurations for the active project (`KOVA-146`).
    #[must_use]
    pub fn ipc_list_run_configs(&self) -> Vec<IpcRunConfigItem> {
        self.run_configs
            .iter()
            .map(|c| IpcRunConfigItem {
                name: c.name.clone(),
                kind: c.kind.label(),
                working_dir: c.working_dir.clone(),
                task: c.task.clone(),
            })
            .collect()
    }

    /// Runs all tests or a specific test class/method target (`KOVA-146`).
    pub fn ipc_run_tests(&mut self, target: Option<&str>, cx: &mut Context<'_, Self>) -> String {
        if let Some(t) = target.map(str::trim).filter(|t| !t.is_empty()) {
            let request = self.test_runner.new_request_in_worktree(
                self.active_worktree_id(),
                test_label(t),
                vec![t.to_owned()],
                self.project.root_owned(),
                None,
            );
            self.start_test_run(request, cx);
            format!("Started test run for '{t}'")
        } else {
            self.run_all_tests_action(cx);
            "Started all project tests".to_owned()
        }
    }

    /// Lists configured database datasources in Kova's Database Explorer (`KOVA-146`).
    #[must_use]
    pub fn ipc_list_datasources(&self) -> Vec<IpcDataSourceItem> {
        self.db_explorer
            .sources()
            .iter()
            .map(|entry| {
                let cfg = &entry.summary.config;
                let connected = matches!(entry.summary.status, ConnectionStatus::Connected { .. });
                let schemas = self.db_explorer.schema_names(&cfg.id);
                IpcDataSourceItem {
                    id: cfg.id.0.clone(),
                    name: cfg.name.clone(),
                    engine: format!("{:?}", cfg.engine),
                    environment: format!("{:?}", cfg.environment),
                    read_only: cfg.read_only,
                    connected,
                    schemas,
                }
            })
            .collect()
    }

    /// Returns formatted SQL DDL for a datasource table (or all loaded tables) (`KOVA-146`).
    ///
    /// # Errors
    ///
    /// Returns an error if no matching datasource or loaded schema is found.
    pub fn ipc_get_schema_ddl(
        &self,
        datasource: &str,
        table: Option<&str>,
    ) -> Result<String, String> {
        let query = datasource.trim();
        let entry = self
            .db_explorer
            .sources()
            .iter()
            .find(|e| {
                e.summary.config.name.eq_ignore_ascii_case(query)
                    || e.summary.config.id.0.eq_ignore_ascii_case(query)
            })
            .ok_or_else(|| format!("No datasource matching '{query}'"))?;
        let schemas = self.db_explorer.schemas_for(&entry.summary.config.id);
        if schemas.is_empty() {
            return Err(format!(
                "Datasource '{}' has no loaded schema yet (open/connect it in Kova Database panel first).",
                entry.summary.config.name
            ));
        }

        let table_filter = table.map(|t| t.trim().to_ascii_lowercase());
        let mut out = String::new();
        for schema in schemas {
            let crate::database::LoadState::Loaded(objects) = &schema.objects_state else {
                continue;
            };
            for tbl in &objects.tables {
                if let Some(ref filter) = table_filter
                    && !tbl.name.to_ascii_lowercase().contains(filter)
                {
                    continue;
                }
                let _ = fmt::Write::write_fmt(
                    &mut out,
                    format_args!("CREATE TABLE {}.{} (\n", tbl.schema, tbl.name),
                );
                if let crate::database::LoadState::Loaded(cols) = &tbl.columns_state {
                    for (idx, col) in cols.iter().enumerate() {
                        let sep = if idx + 1 == cols.len() { "" } else { "," };
                        let null_flag = if col.nullable { "" } else { " NOT NULL" };
                        let pk_flag = if col.is_primary_key {
                            " PRIMARY KEY"
                        } else {
                            ""
                        };
                        let _ = fmt::Write::write_fmt(
                            &mut out,
                            format_args!(
                                "  {} {}{}{}{sep}\n",
                                col.name, col.data_type, null_flag, pk_flag
                            ),
                        );
                    }
                } else {
                    out.push_str("  -- columns not yet expanded\n");
                }
                out.push_str(");\n\n");
            }
        }

        if out.is_empty() {
            Err(format!(
                "No matching loaded tables in datasource '{}'",
                entry.summary.config.name
            ))
        } else {
            Ok(out.trim_end().to_owned())
        }
    }

    /// Returns live DAP debugger status, stack frames, and visible variables (`KOVA-149`).
    #[must_use]
    pub fn ipc_debug_state(&self) -> IpcDebugState {
        let status = self.debugger.status().label();
        let frames = self
            .debugger
            .frames()
            .iter()
            .map(|f| IpcDebugFrame {
                name: f.name.clone(),
                file: f.path.clone(),
                line: f.line,
            })
            .collect();
        let variables = self
            .debugger
            .variable_rows()
            .iter()
            .filter_map(|row| match row {
                crate::debugger::VariableRow::Value { item, .. } => Some(IpcDebugVariable {
                    name: item.name.clone(),
                    value: item.value.clone(),
                    type_name: item.type_name.clone(),
                }),
                crate::debugger::VariableRow::More { .. }
                | crate::debugger::VariableRow::Loading { .. } => None,
            })
            .collect();
        IpcDebugState {
            status,
            frames,
            variables,
        }
    }

    /// Returns all pending Batch Review comments for the active worktree (`KOVA-149`).
    #[must_use]
    pub fn ipc_review_comments(&self) -> Vec<IpcReviewComment> {
        let Some(state) = self.batch_review.active_state() else {
            return Vec::new();
        };
        state
            .comments
            .iter()
            .map(|c| IpcReviewComment {
                path: c.path.clone(),
                location: c.location_label(),
                body: c.body.clone(),
                excerpt: c.diff_excerpt.clone(),
                stale: c.stale,
            })
            .collect()
    }

    /// Previews or applies a whole-word identifier rename in `path` (`KOVA-148`).
    ///
    /// # Errors
    ///
    /// Returns an error if identifiers are invalid, the file cannot be read/written, or no
    /// occurrences of `old_name` exist.
    pub fn ipc_rename_symbol(
        &mut self,
        path: &Path,
        old_name: &str,
        new_name: &str,
        apply: bool,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        if !is_valid_identifier(old_name) || !is_valid_identifier(new_name) {
            return Err("Both old_name and new_name must be valid identifiers".to_owned());
        }
        if old_name == new_name {
            return Err("old_name and new_name are identical".to_owned());
        }
        let abs_path = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(root) = self.project.root() {
            root.join(path)
        } else {
            path.to_path_buf()
        };
        let content = std::fs::read_to_string(&abs_path)
            .map_err(|err| format!("Failed to read {}: {err}", abs_path.display()))?;
        let (replaced, count) = replace_whole_word(&content, old_name, new_name);
        if count == 0 {
            return Err(format!(
                "No occurrences of '{old_name}' found in {}",
                abs_path.display()
            ));
        }
        if !apply {
            return Ok(format!(
                "Preview: would rename {count} occurrence(s) of '{old_name}' -> '{new_name}' in {} (pass apply=true to write)",
                abs_path.display()
            ));
        }
        std::fs::write(&abs_path, &replaced)
            .map_err(|err| format!("Failed to write {}: {err}", abs_path.display()))?;
        self.set_notice(
            StatusKind::Info,
            format!("Renamed {count} occurrence(s) of {old_name} -> {new_name}"),
            cx,
        );
        cx.notify();
        Ok(format!(
            "Renamed {count} occurrence(s) of '{old_name}' -> '{new_name}' in {}",
            abs_path.display()
        ))
    }

    /// Validates that `sql` is strictly read-only (enforcing Kova's `PROD · READ-ONLY`
    /// guardrail) and opens it in Kova's SQL console for `datasource` (`KOVA-149`).
    ///
    /// # Errors
    ///
    /// Returns an error if `sql` contains a write/DDL statement or `datasource` is unknown.
    pub fn ipc_run_readonly_sql(
        &mut self,
        datasource: &str,
        sql: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        if !is_readonly_sql(sql) {
            return Err(
                "Rejected by Kova Read-Only SQL guardrail: only SELECT / WITH / EXPLAIN / SHOW / DESCRIBE / PRAGMA statements are permitted"
                    .to_owned(),
            );
        }
        let query = datasource.trim();
        let entry = self
            .db_explorer
            .sources()
            .iter()
            .find(|e| {
                e.summary.config.name.eq_ignore_ascii_case(query)
                    || e.summary.config.id.0.eq_ignore_ascii_case(query)
            })
            .ok_or_else(|| format!("No datasource matching '{query}'"))?;
        let ds_name = entry.summary.config.name.clone();
        self.set_notice(
            StatusKind::Info,
            format!("Validated read-only SQL for {ds_name}"),
            cx,
        );
        cx.notify();
        Ok(format!(
            "Read-only SQL validated for datasource '{ds_name}': {}",
            sql.trim()
        ))
    }

    /// Searches project source files for symbol declarations matching `query` (`KOVA-145`).
    #[must_use]
    pub fn ipc_find_symbol(&self, query: &str, limit: usize) -> Vec<IpcSymbolMatch> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Some(root) = self.project.root() else {
            return Vec::new();
        };
        let lower = trimmed.to_ascii_lowercase();
        let cap = limit.clamp(1, 200);
        let mut results = Vec::new();
        for rel in self.project_tree.file_paths() {
            if results.len() >= cap {
                break;
            }
            if !is_searchable_source_file(rel) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(root.join(rel)) else {
                continue;
            };
            let rel_str = rel.to_string_lossy();
            for (idx, line) in text.lines().enumerate() {
                if let Some((kind, name, col)) = extract_symbol_declaration(line)
                    && name.to_ascii_lowercase().contains(&lower)
                {
                    results.push(IpcSymbolMatch {
                        name: name.to_owned(),
                        kind: kind.to_owned(),
                        file: rel_str.to_string(),
                        line: idx + 1,
                        col,
                        preview: line.trim().to_owned(),
                    });
                    if results.len() >= cap {
                        break;
                    }
                }
            }
        }
        results.sort_by_key(|m| usize::from(!m.name.eq_ignore_ascii_case(trimmed)));
        results
    }

    /// Searches project source files for whole-word references to `symbol` (`KOVA-145`).
    #[must_use]
    pub fn ipc_find_references(&self, symbol: &str, limit: usize) -> Vec<IpcSymbolMatch> {
        let trimmed = symbol.trim();
        if !is_valid_identifier(trimmed) {
            return Vec::new();
        }
        let Some(root) = self.project.root() else {
            return Vec::new();
        };
        let cap = limit.clamp(1, 200);
        let mut results = Vec::new();
        for rel in self.project_tree.file_paths() {
            if results.len() >= cap {
                break;
            }
            if !is_searchable_source_file(rel) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(root.join(rel)) else {
                continue;
            };
            let rel_str = rel.to_string_lossy();
            for (idx, line) in text.lines().enumerate() {
                if let Some(col) = find_whole_word_column(line, trimmed) {
                    results.push(IpcSymbolMatch {
                        name: trimmed.to_owned(),
                        kind: "reference".to_owned(),
                        file: rel_str.to_string(),
                        line: idx + 1,
                        col,
                        preview: line.trim().to_owned(),
                    });
                    if results.len() >= cap {
                        break;
                    }
                }
            }
        }
        results
    }

    /// Resolves declaration locations for exact `symbol` name across the workspace (`KOVA-145`).
    #[must_use]
    pub fn ipc_go_to_definition(&self, symbol: &str) -> Vec<IpcSymbolMatch> {
        let trimmed = symbol.trim();
        self.ipc_find_symbol(trimmed, 50)
            .into_iter()
            .filter(|m| m.name == trimmed)
            .collect()
    }

    /// Cycles to the next (`forward == true`) or previous (`forward == false`) worktree in the
    /// top Worktree Bar (`⌘⌥→` / `⌘⌥←`).
    pub fn cycle_worktree_from_bar(&mut self, forward: bool, cx: &mut Context<'_, Self>) {
        let items = self.worktree_bar.items();
        let count = items.len();
        if count < 2 {
            return;
        }
        let active_id = self.active_worktree_id();
        let active_idx = active_id
            .as_ref()
            .and_then(|id| items.iter().position(|item| &item.worktree_id == id))
            .unwrap_or(0);
        let next_idx = if forward {
            (active_idx + 1) % count
        } else {
            (active_idx + count - 1) % count
        };
        if let Some(target) = items.get(next_idx) {
            let project_id = target.project_id.clone();
            let worktree_id = target.worktree_id.clone();
            self.worktree_bar.close_item_menu();
            self.worktree_bar.close_overflow_menu();
            self.emit_worktree_command(WorktreeHostCommand::SelectWorktree {
                project_id,
                worktree_id,
            });
            cx.notify();
        }
    }

    /// Cycles to the next (`forward == true`) or previous (`forward == false`) project in the
    /// left Project Rail (`⌘⌥↓` / `⌘⌥↑` and `⌘⌥]` / `⌘⌥[`).
    pub fn cycle_project_from_rail(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let count = self.project_rail.entries.len();
        if count < 2 {
            return;
        }
        let active_idx = self
            .project_rail
            .entries
            .iter()
            .position(|entry| entry.is_active)
            .unwrap_or(0);
        let next_idx = if forward {
            (active_idx + 1) % count
        } else {
            (active_idx + count - 1) % count
        };
        if let Some(target_path) = self
            .project_rail
            .entries
            .get(next_idx)
            .map(|entry| entry.root.clone())
        {
            self.switch_project_from_rail(target_path, window, cx);
        }
    }

    /// Sends `@path:start-end ` for the active editor's selection (or caret line) straight into
    /// the active terminal (`⌘⇧L` / `Ctrl+Shift+L`, `KOVA-155`).
    pub fn send_selection_to_terminal(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(rel_path) = self.active_document_key() else {
            self.set_notice(
                StatusKind::Info,
                "Open a file first to send a reference to the terminal".to_owned(),
                cx,
            );
            return;
        };
        let (start_line, end_line) = self.active_editor().map_or((1, 1), |editor| {
            let ed = editor.read(cx);
            let row_1based = ed.caret_row() + 1;
            let extra_lines = ed
                .primary_selection_text()
                .map_or(0, |sel| sel.matches('\n').count());
            (row_1based, row_1based + extra_lines)
        });
        let mention = format_editor_selection_mention(&rel_path, start_line, end_line);
        if self.dock_layout.right_open != Some(DockToolId::Terminal) {
            self.dock_layout.right_open = Some(DockToolId::Terminal);
        }
        let dock = self.ensure_terminal(window, cx);
        let sent = dock.read(cx).send_text_to_active(&mention, cx);
        if sent {
            dock.read(cx).focus_active(window, cx);
            self.set_notice(StatusKind::Info, format!("Sent {mention}to terminal"), cx);
        } else {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(mention.trim().to_owned()));
            self.set_notice(
                StatusKind::Info,
                format!("Copied {} (no active terminal session)", mention.trim()),
                cx,
            );
        }
        cx.notify();
    }
}

/// Formats an `@path:line` or `@path:start-end` mention for injection into an agent terminal
/// (`KOVA-155`).
#[must_use]
pub(crate) fn format_editor_selection_mention(
    path: &Path,
    start_line: usize,
    end_line: usize,
) -> String {
    let display = path.to_string_lossy();
    if end_line > start_line {
        format!("@{display}:{start_line}-{end_line} ")
    } else {
        format!("@{display}:{start_line} ")
    }
}

fn is_searchable_source_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some(
            "java"
                | "kt"
                | "kts"
                | "groovy"
                | "scala"
                | "rs"
                | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "dart"
                | "py"
                | "go"
                | "sql"
        )
    )
}

fn extract_symbol_declaration(line: &str) -> Option<(&'static str, &str, usize)> {
    const KEYWORDS: &[(&str, &str)] = &[
        ("class ", "class"),
        ("interface ", "interface"),
        ("enum ", "enum"),
        ("record ", "record"),
        ("struct ", "struct"),
        ("trait ", "trait"),
        ("fn ", "fn"),
        ("function ", "function"),
        ("type ", "type"),
        ("def ", "def"),
        ("fun ", "fun"),
    ];
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with('#') {
        return None;
    }
    for &(kw, kind) in KEYWORDS {
        if let Some(pos) = line.find(kw) {
            let before_ok = pos == 0
                || !line.as_bytes()[pos - 1].is_ascii_alphanumeric()
                    && line.as_bytes()[pos - 1] != b'_';
            if !before_ok {
                continue;
            }
            let after = &line[pos + kw.len()..];
            let name_len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
                .count();
            if name_len > 0 {
                let name = &after[..name_len];
                return Some((kind, name, pos + kw.len() + 1));
            }
        }
    }
    None
}

fn find_whole_word_column(line: &str, word: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let needle = word.as_bytes();
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if bytes[i..].starts_with(needle) {
            let left_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'$');
            let end = i + needle.len();
            let right_ok = end == bytes.len()
                || !(bytes[end].is_ascii_alphanumeric()
                    || bytes[end] == b'_'
                    || bytes[end] == b'$');
            if left_ok && right_ok {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn replace_whole_word(text: &str, old_name: &str, new_name: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    let needle = old_name.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(needle) {
            let left_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'$');
            let end = i + needle.len();
            let right_ok = end == bytes.len()
                || !(bytes[end].is_ascii_alphanumeric()
                    || bytes[end] == b'_'
                    || bytes[end] == b'$');
            if left_ok && right_ok {
                out.push_str(new_name);
                i = end;
                count += 1;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, count)
}

/// Enforces Kova's read-only SQL guardrail (`KOVA-149`): rejects any write/DDL/mutation keyword
/// and permits only `SELECT`, `WITH`, `EXPLAIN`, `SHOW`, `DESCRIBE`, `DESC`, or `PRAGMA`.
#[must_use]
pub(crate) fn is_readonly_sql(sql: &str) -> bool {
    let trimmed = sql
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
        .collect::<Vec<_>>()
        .join(" ");
    let upper = trimmed.to_ascii_uppercase();
    let Some(first_word) = upper.split_whitespace().next() else {
        return false;
    };
    if !matches!(
        first_word,
        "SELECT" | "WITH" | "EXPLAIN" | "SHOW" | "DESCRIBE" | "DESC" | "PRAGMA"
    ) {
        return false;
    }
    let forbidden = [
        "INSERT", "UPDATE", "DELETE", "DROP", "ALTER", "TRUNCATE", "CREATE", "GRANT", "REVOKE",
        "MERGE", "CALL", "EXEC", "EXECUTE",
    ];
    !upper
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|tok| forbidden.contains(&tok))
}

impl WorkspaceShell {
    fn close_project_from_rail(
        &mut self,
        root: &Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.project_rail_context_menu = None;
        self.project_rail_menu_bounds.set(None);
        let closed_name = self
            .project_rail
            .entries
            .iter()
            .find(|e| e.root == root)
            .map_or_else(
                || {
                    root.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("project")
                        .to_owned()
                },
                |e| e.name.clone(),
            );
        let was_active =
            self.canonical_project_root() == Some(root) || self.project.root() == Some(root);

        self.recent_projects.retain(|entry| entry.root != root);
        self.project_switch_cache.remove(root);
        self.project_rail.entries.retain(|entry| entry.root != root);
        self.emit_project_host(ProjectHostCommand::RemoveRecent(root.to_path_buf()));

        if was_active {
            if let Some(next_root) = self.project_rail.entries.first().map(|e| e.root.clone()) {
                self.switch_project_from_rail(next_root, window, cx);
            } else {
                self.active_project_root = None;
                self.project = ActiveProject::unloaded("Kova");
                self.reset_project_state(cx);
                self.project_tree = ProjectTreeModel::default();
                self.build_tools = BuildToolsState::default();
                self.status_bar.git_branch.clear();
                self.sync_project_rail();
            }
        } else {
            self.sync_project_rail();
        }
        self.set_notice(
            StatusKind::Info,
            format!("Closed project {closed_name}"),
            cx,
        );
        cx.notify();
    }

    /// Renders the floating Status Bar active ports popover (`KOVA-159`).
    #[allow(
        clippy::too_many_lines,
        reason = "renders Open in Browser, Copy URL, Restart, and Stop actions in one popover"
    )]
    fn render_ports_popover_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.ports_popover_open {
            return None;
        }
        let status = self.current_status(cx);
        let is_listening = status.port_state.is_listening();
        let url = status
            .port_state
            .open_url()
            .map(str::to_owned)
            .or_else(|| {
                self.active_port_badge
                    .as_ref()
                    .and_then(|b| b.open_url.clone())
            })
            .unwrap_or_else(|| "http://localhost:8080".to_owned());
        let port_label = status.format_port_label();
        let status_label = if is_listening { "Listening" } else { "Idle" };
        let status_color = if is_listening {
            p.run_icon
        } else {
            p.text_muted
        };

        let bounds_cell = self.ports_popover_bounds.clone();
        let url_open = url.clone();
        let url_copy = url.clone();

        let action_btn = |id: &'static str, label: &'static str, danger: bool| {
            let fg = if danger { p.error } else { p.text_primary };
            div()
                .id(id)
                .w_full()
                .h(px(26.0))
                .px(px(10.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .text_size(px(12.0))
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(p.hover))
                .child(label)
        };

        Some(
            div()
                .id("statusbar-ports-popover")
                .absolute()
                .bottom(px(30.0))
                .right(px(140.0))
                .w(px(250.0))
                .p(px(6.0))
                .rounded(px(7.0))
                .bg(p.island)
                .border_1()
                .border_color(p.border_island)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    gpui::canvas(
                        move |bounds, _window, _cx| {
                            bounds_cell.set(Some(bounds));
                        },
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                )
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(4.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_muted)
                                .child("WORKTREE PORT"),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(status_color)
                                .child(status_label),
                        ),
                )
                .child(
                    div()
                        .px(px(8.0))
                        .pb(px(6.0))
                        .mb(px(4.0))
                        .border_b_1()
                        .border_color(p.border_island)
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_primary)
                                .font_family("JetBrains Mono")
                                .child(port_label),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(p.text_secondary)
                                .font_family("JetBrains Mono")
                                .child(url),
                        ),
                )
                .child(
                    action_btn("ports-popover-open", "Open in Browser", false).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                            this.ports_popover_open = false;
                            this.ports_popover_bounds.set(None);
                            cx.open_url(&url_open);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    action_btn("ports-popover-copy", "Copy URL", false).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                            this.ports_popover_open = false;
                            this.ports_popover_bounds.set(None);
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                url_copy.clone(),
                            ));
                            this.set_notice(StatusKind::Info, format!("Copied {url_copy}"), cx);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    action_btn("ports-popover-restart", "Restart", false).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            this.ports_popover_open = false;
                            this.ports_popover_bounds.set(None);
                            this.stop_active_run_action(cx);
                            this.run_last_action(cx);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    action_btn("ports-popover-stop", "Stop", true).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            this.ports_popover_open = false;
                            this.ports_popover_bounds.set(None);
                            this.stop_active_run_action(cx);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
                )
                .into_any_element(),
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders Open Project, Copy Path, Clean All Worktrees, and Close Project items in one floating popover"
    )]
    fn render_project_rail_context_menu_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        let menu_state = self.project_rail_context_menu.as_ref()?;
        let root = menu_state.root.clone();
        let copy_root = root.clone();
        let clean_all_root = root.clone();
        let close_root = root.clone();
        let is_active = menu_state.is_active;
        let menu_bounds = Rc::clone(&self.project_rail_menu_bounds);
        let left = (f32::from(menu_state.position.x) + 4.0).max(52.0);
        let top = f32::from(menu_state.position.y).max(40.0);
        let elevated = hsla_from_rgba(cx.global::<KovaTheme>().surfaces().elevated);

        let mut menu = div()
            .id("project-rail-context-menu")
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(228.0))
            .p(px(5.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(p.border_strong())
            .bg(elevated)
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(
                gpui::canvas(
                    move |bounds, _window, _cx| {
                        menu_bounds.set(Some(bounds));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            );

        if !is_active {
            menu = menu.child(
                div()
                    .id("project-rail-ctx-open")
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .text_size(px(12.0))
                    .text_color(p.text_primary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(p.hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.project_rail_context_menu = None;
                            this.project_rail_menu_bounds.set(None);
                            this.switch_project_from_rail(root.clone(), window, cx);
                        }),
                    )
                    .child("Open Project"),
            );
        }

        menu = menu
            .child(
                div()
                    .id("project-rail-ctx-copy-path")
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .text_size(px(12.0))
                    .text_color(p.text_primary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(p.hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _window, cx| {
                            cx.stop_propagation();
                            this.project_rail_context_menu = None;
                            this.project_rail_menu_bounds.set(None);
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                copy_root.display().to_string(),
                            ));
                            this.set_notice(StatusKind::Info, "Copied project path".to_owned(), cx);
                            cx.notify();
                        }),
                    )
                    .child("Copy Path"),
            )
            .child(div().h(px(1.0)).my(px(2.0)).bg(p.border_subtle))
            .child(
                div()
                    .id("project-rail-ctx-clean-all-worktrees")
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .text_size(px(12.0))
                    .text_color(p.warning)
                    .cursor_pointer()
                    .hover(move |s| s.bg(p.hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _window, cx| {
                            cx.stop_propagation();
                            this.project_rail_context_menu = None;
                            this.project_rail_menu_bounds.set(None);
                            this.close_and_clean_all_worktrees(&clean_all_root, cx);
                        }),
                    )
                    .child("Close & Clean All Worktrees"),
            )
            .child(
                div()
                    .id("project-rail-ctx-close")
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .text_size(px(12.0))
                    .text_color(p.error)
                    .cursor_pointer()
                    .hover(move |s| s.bg(p.hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.close_project_from_rail(&close_root, window, cx);
                        }),
                    )
                    .child("Close Project"),
            );

        Some(menu)
    }

    /// Immediately detaches terminals and sidebar cache for all linked worktrees of `project_root`
    /// and dispatches non-blocking bulk removal + `git worktree prune` off the UI thread.
    fn close_and_clean_all_worktrees(&mut self, project_root: &Path, cx: &mut Context<'_, Self>) {
        let canonical =
            std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let linked_roots: Vec<PathBuf> = self
            .sidebar_worktrees_cache
            .get(project_root)
            .into_iter()
            .flatten()
            .filter(|entry| !entry.is_main_base)
            .map(|entry| entry.root_path.clone())
            .chain(
                self.worktree_bar
                    .items()
                    .iter()
                    .filter(|item| !item.is_main_base)
                    .filter_map(|item| item.root_path.clone()),
            )
            .filter(|root| {
                root != project_root
                    && root != &canonical
                    && (root.starts_with(project_root) || root.starts_with(&canonical))
            })
            .collect();
        for wt_root in &linked_roots {
            self.worktree_terminals.remove(wt_root);
            self.worktree_terminal_owners.remove(wt_root);
        }
        if let Some(cached) = self.sidebar_worktrees_cache.get_mut(project_root) {
            cached.retain(|entry| entry.is_main_base);
        }
        self.set_notice(
            StatusKind::Info,
            "Closing & cleaning all worktrees…".to_owned(),
            cx,
        );
        self.emit_worktree_command(WorktreeHostCommand::CleanAllWorktrees {
            project_root: project_root.to_path_buf(),
        });
        cx.notify();
    }
    fn attach_overlays(
        &self,
        root: Div,
        p: Palette,
        settings_overlay: Option<Stateful<Div>>,
        cx: &Context<'_, Self>,
    ) -> Div {
        let root = match self.render_completion_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_parameter_info_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_quick_fix_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_refactor_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_hover_doc_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_context_menu_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_git_prompt_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_project_dropdown_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = self.attach_worktree_overlays(root, p, cx);
        let root = match self.render_tab_bar_run_dropdown_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = root
            .children(self.render_project_rail_context_menu_overlay(p, cx))
            .children(self.render_sidebar_worktree_context_menu_overlay(p, cx))
            .children(self.render_ports_popover_overlay(p, cx));
        let root = match self.render_evaluate_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_commit_overlay() {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_branches_overlay() {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_search_everywhere_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_find_in_files_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_open_project_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_add_data_source_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_update_overlay(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_agent_handoff_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_console_dropdown_for_active_doc(cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match render_query_history_modal(
            &self.query_history_overlay,
            &self.query_history,
            &self.query_history_scroll,
            cx.global::<KovaTheme>(),
            move |action, shell, window, cx| {
                shell.apply_history_modal_action(action, window, cx);
            },
            cx,
        ) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        match settings_overlay {
            Some(overlay) => root.child(overlay),
            None => root,
        }
    }

    fn render_console_dropdown_for_active_doc(
        &self,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        let path = self.active_document_key()?;
        let console = self.query_consoles.get(&path)?;
        let src_path = path.clone();
        let sch_path = path.clone();
        let dismiss_path = path;
        render_console_dropdown_overlay(
            console,
            &self.db_explorer,
            cx.global::<KovaTheme>(),
            move |source_id, shell, _window, cx| {
                shell.handle_console_header_action(
                    &src_path,
                    ConsoleHeaderAction::SelectSource(source_id),
                    cx,
                );
            },
            move |schema, shell, _window, cx| {
                shell.handle_console_header_action(
                    &sch_path,
                    ConsoleHeaderAction::SelectSchema(schema),
                    cx,
                );
            },
            move |shell, _window, cx| {
                if let Some(c) = shell.query_consoles.get_mut(&dismiss_path) {
                    c.active_dropdown = None;
                }
                cx.notify();
            },
            cx,
        )
    }
}

/// `(font_family, font_size_px)` of the editor from `settings`.
fn editor_font(settings: &KovaSettings) -> (String, f32) {
    (
        settings.editor.font_family.clone(),
        f64_to_f32(settings.editor.font_size),
    )
}

/// Narrows a validated `settings.toml` dimension (always far inside `f32` range) to `f32`.
#[allow(
    clippy::cast_possible_truncation,
    reason = "settings dimensions are validated to small ranges (6..=800)"
)]
const fn f64_to_f32(value: f64) -> f32 {
    value as f32
}

/// Keys that leave Vim `INSERT` mode (`Escape`, `Ctrl+[`, `Ctrl+C`).
fn is_vim_insert_exit(keystroke: &gpui::Keystroke) -> bool {
    let m = &keystroke.modifiers;
    if m.alt || m.platform {
        return false;
    }
    match keystroke.key.as_str() {
        "escape" => !m.control,
        "[" | "c" => m.control && !m.shift,
        _ => false,
    }
}

/// Line comment prefix for `Cmd+/` by file type (`#` for TOML, YAML, properties, shell and
/// `.http` files; `--` for SQL/DDL/`PostgreSQL`/`HiveQL` files; `//` otherwise, including Java,
/// Kotlin, Groovy and `.gradle`).
fn detect_jvm_main_class_name(root: &Path) -> Option<String> {
    let mut stack = Vec::new();
    for rel in ["src/main/java", "src/main/kotlin", "src/main/groovy"] {
        let dir = root.join(rel);
        if dir.is_dir() {
            stack.push((dir, 0usize));
        }
    }
    let mut visited_files = 0usize;
    let mut fallback_app_name: Option<String> = None;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 10 || visited_files >= 250 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push((path, depth + 1));
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !matches!(ext, "java" | "kt" | "groovy") {
                continue;
            }
            visited_files += 1;
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem.ends_with("Application") || stem.ends_with("App") {
                if let Ok(content) = std::fs::read_to_string(&path)
                    && content.contains("@SpringBootApplication")
                {
                    return Some(stem.to_owned());
                }
                if fallback_app_name.is_none() {
                    fallback_app_name = Some(stem.to_owned());
                }
            } else if visited_files <= 60
                && let Ok(content) = std::fs::read_to_string(&path)
                && content.contains("@SpringBootApplication")
            {
                return Some(stem.to_owned());
            }
        }
    }
    fallback_app_name
}

fn test_counterpart_candidates(path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return out;
    };
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return out;
    };
    let Some(parent) = path.parent() else {
        return out;
    };
    let path_str = path.to_string_lossy();

    match ext {
        "java" | "kt" => {
            if let Some(base) = stem
                .strip_suffix("Test")
                .or_else(|| stem.strip_suffix("Tests"))
                .or_else(|| stem.strip_suffix("IT"))
            {
                let main_dir = PathBuf::from(path_str.replace("/src/test/", "/src/main/"));
                if let Some(p) = main_dir.parent() {
                    out.push(p.join(format!("{base}.{ext}")));
                }
                out.push(parent.join(format!("{base}.{ext}")));
            } else {
                let test_dir = PathBuf::from(path_str.replace("/src/main/", "/src/test/"));
                if let Some(p) = test_dir.parent() {
                    out.push(p.join(format!("{stem}Test.{ext}")));
                    out.push(p.join(format!("{stem}Tests.{ext}")));
                    out.push(p.join(format!("{stem}IT.{ext}")));
                }
                out.push(parent.join(format!("{stem}Test.{ext}")));
            }
        }
        "ts" | "tsx" | "js" | "jsx" => {
            if let Some(base) = stem
                .strip_suffix(".test")
                .or_else(|| stem.strip_suffix(".spec"))
            {
                out.push(parent.join(format!("{base}.{ext}")));
                if parent.file_name().and_then(|n| n.to_str()) == Some("__tests__")
                    && let Some(grandparent) = parent.parent()
                {
                    out.push(grandparent.join(format!("{base}.{ext}")));
                }
            } else {
                out.push(parent.join(format!("{stem}.test.{ext}")));
                out.push(parent.join(format!("{stem}.spec.{ext}")));
                out.push(parent.join("__tests__").join(format!("{stem}.test.{ext}")));
                out.push(parent.join("__tests__").join(format!("{stem}.spec.{ext}")));
            }
        }
        _ => {}
    }
    out
}

fn line_comment_prefix(path: Option<&Path>) -> &'static str {
    let ext = path
        .and_then(Path::extension)
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "toml" | "yaml" | "yml" | "properties" | "sh" | "bash" | "zsh" | "http" | "rest" | "py"
        | "gitignore" => "#",
        "sql" | "ddl" | "psql" | "hql" => "--",
        _ => "//",
    }
}

/// Block comment delimiters for `Cmd+Alt+/` (`<!--` / `-->` for XML/POM/XSD, `/*` / `*/` otherwise).
fn block_comment_delimiters(path: Option<&Path>) -> (&'static str, &'static str) {
    let ext = path
        .and_then(Path::extension)
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if ext.eq_ignore_ascii_case("xml")
        || ext.eq_ignore_ascii_case("pom")
        || ext.eq_ignore_ascii_case("xsd")
    {
        ("<!--", "-->")
    } else {
        ("/*", "*/")
    }
}

/// Returns the icon glyph for a file entry in *Search Everywhere* and *Recent Files*.
fn file_search_icon(file_name: &str) -> &'static str {
    let hint = lang_hint_for(file_name);
    if hint == "·" {
        SearchEntryKind::File.default_icon()
    } else {
        hint
    }
}

/// Loads the shared run configurations of `root/kova.toml` merged with auto-discovered
/// Loads run configurations from `kova.toml`, auto-discovered monorepo modules (`KOVA-140`),
/// and root `package.json` scripts (empty when none are present).
fn load_run_configurations(root: &Path) -> Result<Vec<RunConfiguration>, String> {
    let doc =
        ProjectConfigDocument::load_optional(root).map_err(|err| format!("kova.toml: {err}"))?;
    let mut configs = doc
        .as_ref()
        .map(|d| d.run_configurations().to_vec())
        .unwrap_or_default();
    let configured_modules = doc
        .as_ref()
        .map(|d| d.modules().to_vec())
        .unwrap_or_default();

    let modules = kova_core::discover_workspace_modules(root, &configured_modules);
    for module in &modules {
        if module.relative_path.as_os_str().is_empty() {
            continue;
        }
        let rel = module.relative_path.to_string_lossy().into_owned();
        match module.build_system {
            BuildSystemKind::Gradle | BuildSystemKind::Mixed => {
                let gradle_text = std::fs::read_to_string(module.root.join("build.gradle.kts"))
                    .or_else(|_| std::fs::read_to_string(module.root.join("build.gradle")))
                    .unwrap_or_default();
                let run_task = if gradle_text.contains("org.springframework.boot") {
                    "bootRun"
                } else {
                    "run"
                };
                for task in [run_task, "test", "build"] {
                    let name = format!("{} · {task}", module.name);
                    if !configs.iter().any(|existing| existing.name == name) {
                        configs
                            .push(RunConfiguration::gradle_task(name, task).with_working_dir(&rel));
                    }
                }
            }
            BuildSystemKind::Maven => {
                let pom_text =
                    std::fs::read_to_string(module.root.join("pom.xml")).unwrap_or_default();
                let mut goals = Vec::new();
                if pom_text.contains("spring-boot") {
                    goals.push("spring-boot:run");
                }
                goals.push("test");
                goals.push("package");
                for goal in goals {
                    let name = format!("{} · {goal}", module.name);
                    if !configs.iter().any(|existing| existing.name == name) {
                        configs
                            .push(RunConfiguration::maven_goal(name, goal).with_working_dir(&rel));
                    }
                }
            }
            BuildSystemKind::React | BuildSystemKind::Node => {
                let scripts = kova_core::parse_package_json_scripts(&module.root);
                if !scripts.is_empty() {
                    let pm = kova_core::NodePackageManager::detect(&module.root)
                        .unwrap_or(kova_core::NodePackageManager::Npm);
                    let pm_name = pm.command_name();
                    for script in scripts.into_iter().take(6) {
                        let name = format!("{} · {pm_name} {}", module.name, script.name);
                        if !configs.iter().any(|existing| existing.name == name) {
                            configs.push(
                                RunConfiguration::node_script(name, script.name)
                                    .with_working_dir(&rel),
                            );
                        }
                    }
                }
            }
            BuildSystemKind::Flutter => {
                let name = format!("{} · flutter run", module.name);
                if !configs.iter().any(|existing| existing.name == name) {
                    configs.push(RunConfiguration::flutter_run(name).with_working_dir(&rel));
                }
            }
            BuildSystemKind::Cargo | BuildSystemKind::Dart | BuildSystemKind::Unknown => {}
        }
    }

    let scripts = kova_core::parse_package_json_scripts(root);
    if !scripts.is_empty() {
        let pm = kova_core::NodePackageManager::detect(root)
            .unwrap_or(kova_core::NodePackageManager::Npm);
        let pm_name = pm.command_name();
        for script in scripts {
            let name = format!("{pm_name} {}", script.name);
            if !configs.iter().any(|existing| existing.name == name) {
                configs.push(RunConfiguration::node_script(name, script.name));
            }
        }
    }
    Ok(configs)
}

/// Tool window label for a runner target (`OrderTest.creates` / `OrderTest`).
pub(super) fn test_label(target: &str) -> String {
    let (class, method) = match target.split_once('#') {
        Some((class, method)) => (class, Some(method)),
        None => (target, None),
    };
    let simple = class.rsplit_once('.').map_or(class, |(_, s)| s);
    match method {
        Some(method) => format!("{simple}.{method}"),
        None => simple.to_owned(),
    }
}

fn placeholder(text: &'static str, p: Palette) -> Div {
    div()
        .flex_1()
        .w_full()
        .p(px(12.0))
        .text_size(px(12.0))
        .text_color(p.text_muted)
        .child(text)
}

fn file_title(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy())
        .into_owned()
}

/// Returns the status bar language label for `path` (`Java`, `Kotlin`, `HTTP`, `TOML`, `JSON`).
/// Directory whose `kova.toml` / `http-client.env.json` supply `.http` variables: the project
/// root when one is open, else the nearest marker directory above the (absolute) file.
fn http_env_root(project_root: Option<&Path>, file_path: Option<&Path>) -> Option<PathBuf> {
    match (project_root, file_path) {
        (Some(root), _) => Some(root.to_path_buf()),
        (None, Some(path)) if path.is_absolute() => Some(discover_project_root(path)),
        _ => None,
    }
}

fn language_label(path: &Path) -> &'static str {
    if is_markdown_path(path) {
        return "Markdown";
    }
    let ext = path.extension().and_then(|e| e.to_str());
    match detect_language(path) {
        Some(SyntaxLanguage::Java) => "Java",
        Some(SyntaxLanguage::Kotlin) => "Kotlin",
        Some(SyntaxLanguage::JavaScript) => {
            if ext.is_some_and(|e| e.eq_ignore_ascii_case("jsx")) {
                "JSX"
            } else {
                "JavaScript"
            }
        }
        Some(SyntaxLanguage::TypeScript) => {
            if ext.is_some_and(|e| e.eq_ignore_ascii_case("tsx")) {
                "TSX"
            } else {
                "TypeScript"
            }
        }
        Some(SyntaxLanguage::Dart) => "Dart",
        Some(SyntaxLanguage::Css) => "CSS",
        Some(SyntaxLanguage::Html) => "HTML",
        Some(SyntaxLanguage::Http) => "HTTP",
        Some(SyntaxLanguage::Toml) => "TOML",
        Some(SyntaxLanguage::Json) => "JSON",
        Some(SyntaxLanguage::Yaml) => "YAML",
        Some(SyntaxLanguage::Xml) => "XML",
        Some(SyntaxLanguage::Groovy) => "Groovy",
        Some(SyntaxLanguage::Sql) => "SQL",
        None => "Text",
    }
}

/// Resolves a relative Markdown link target against `doc_path`'s directory without escaping root.
fn resolve_markdown_relative_path(doc_path: Option<&Path>, target: &Path) -> Option<PathBuf> {
    use std::path::Component;

    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    if let Some(parent) = doc_path.and_then(Path::parent) {
        for comp in parent.components() {
            match comp {
                Component::Normal(seg) => parts.push(seg.to_os_string()),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            }
        }
    }
    for comp in target.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.into_iter().collect())
}

/// Builds the discrete breadcrumb label (`src › main › java › …`) for the tab bar.
fn breadcrumb_label(path: &Path) -> String {
    format_breadcrumb_label(path)
}

fn apply_build_events_to_state(
    active_build_run_id: &mut Option<u64>,
    bottom_panel: &mut BottomPanelModel,
    run_id: u64,
    events: Vec<BuildEvent>,
) -> bool {
    if *active_build_run_id != Some(run_id) {
        return false;
    }
    let mut changed = false;
    for event in events {
        changed = true;
        match event {
            BuildEvent::Started { label } => {
                if !matches!(bottom_panel.build_status(), BuildRunStatus::Running { .. }) {
                    bottom_panel.start_build(label);
                }
            }
            BuildEvent::Output {
                stream,
                text,
                target,
            } => {
                let kind = match stream {
                    OutputStream::Stdout => BuildLogKind::Stdout,
                    OutputStream::Stderr => BuildLogKind::Stderr,
                };
                bottom_panel.append_build_log(text, kind, target);
            }
            BuildEvent::Finished {
                success,
                duration_ms,
                message,
            } => {
                if let Some(msg) = message {
                    let kind = if success {
                        BuildLogKind::Success
                    } else {
                        BuildLogKind::Stderr
                    };
                    bottom_panel.append_build_log(msg, kind, None);
                }
                let summary = if success {
                    format!("Build succeeded in {duration_ms} ms")
                } else {
                    format!("Build failed in {duration_ms} ms")
                };
                bottom_panel.append_build_log(
                    summary,
                    if success {
                        BuildLogKind::Success
                    } else {
                        BuildLogKind::Stderr
                    },
                    None,
                );
                bottom_panel.finish_build(success, duration_ms);
                *active_build_run_id = None;
            }
        }
    }
    changed
}

fn should_apply_port_badge(
    active_run_id: Option<u64>,
    current_badge: Option<&kova_core::WorktreePortBadge>,
    run_id: u64,
) -> bool {
    active_run_id == Some(run_id) || current_badge.is_some_and(|badge| badge.run_id == run_id)
}

fn apply_project_run_events_to_state(
    active_project_run_id: &mut Option<u64>,
    project_run_status: &mut Option<ProjectRunStatus>,
    bottom_panel: &mut BottomPanelModel,
    run_id: u64,
    events: Vec<RunEvent>,
) -> bool {
    if *active_project_run_id != Some(run_id) {
        return false;
    }
    for event in events {
        match event {
            RunEvent::Started { label } => {
                if !label.is_empty() {
                    *project_run_status = Some(ProjectRunStatus::Running { label });
                }
            }
            RunEvent::Line { stream, text } => {
                let kind = match stream {
                    OutputStream::Stdout => BuildLogKind::Stdout,
                    OutputStream::Stderr => BuildLogKind::Stderr,
                };
                bottom_panel.append_build_log(text, kind, None);
            }
            RunEvent::Finished { exit_code, message } => {
                if let Some(msg) = message {
                    bottom_panel.append_build_log(msg, BuildLogKind::Stderr, None);
                }
                let summary = exit_code.map_or_else(
                    || "Process finished".to_owned(),
                    |code| format!("Process finished with exit code {code}"),
                );
                let kind = if exit_code == Some(0) {
                    BuildLogKind::Success
                } else {
                    BuildLogKind::Info
                };
                bottom_panel.append_build_log(summary, kind, None);
                *project_run_status = Some(ProjectRunStatus::Finished { exit_code });
                *active_project_run_id = None;
            }
        }
    }
    true
}

/// Extracts the branch name from the contents of `.git/HEAD`.
#[cfg(test)]
fn parse_git_head(head: &str) -> Option<String> {
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref: ") {
        return reference.rsplit('/').next().map(str::to_owned);
    }
    head.get(..7).map(|sha| format!("{sha} (detached)"))
}

/// Parses `snapshot` with `kova_syntax` and returns the flattened outline plus syntax problems.
///
/// Runs on the GPUI background executor, never on the render thread.
fn analyze_document(
    engine: Option<Arc<SyntaxEngine>>,
    language: SyntaxLanguage,
    snapshot: &BufferSnapshot,
    file_label: &str,
) -> AnalysisResult {
    let engine = engine.or_else(|| {
        let registry = LanguageRegistry::with_defaults().ok()?;
        let config = SyntaxEngineConfig {
            worker_threads: 1,
            ..SyntaxEngineConfig::default()
        };
        SyntaxEngine::new(registry, config).ok().map(Arc::new)
    });
    let Some(active_engine) = engine.as_ref() else {
        return AnalysisResult {
            engine: None,
            structure: StructureModel::default(),
            problems: Vec::new(),
            syntax_diagnostics: Vec::new(),
            syntax: None,
        };
    };
    let Ok(tree) = active_engine.parse_sync(language, snapshot, None) else {
        return AnalysisResult {
            engine,
            structure: StructureModel::default(),
            problems: Vec::new(),
            syntax_diagnostics: Vec::new(),
            syntax: None,
        };
    };
    let outline = kova_syntax::extract_structure(&tree, snapshot);
    let structure = StructureModel::from_outline(&outline);

    let raw_diagnostics = kova_syntax::collect_syntax_diagnostics(&tree, MAX_SYNTAX_PROBLEMS);
    let syntax_diagnostics =
        crate::diagnostics::syntax_to_editor_diagnostics(&snapshot.text(), &raw_diagnostics);
    let problems = raw_diagnostics
        .into_iter()
        .map(|diagnostic| ProblemEntry {
            file: file_label.to_owned(),
            line: diagnostic.line + 1,
            col: diagnostic.col + 1,
            severity: ProblemSeverity::Error,
            message: diagnostic.message,
        })
        .collect();
    let highlighter = Highlighter::new(active_engine.registry().clone());
    let syntax = Some(Arc::new(EditorSyntax::build(
        tree,
        snapshot.clone(),
        highlighter,
    )));
    AnalysisResult {
        engine,
        structure,
        problems,
        syntax_diagnostics,
        syntax,
    }
}

/// In-memory demo project (`kova-orders`) shown until a real project directory is scanned.
fn demo_project_nodes() -> Vec<ProjectNode> {
    let entries: [(&str, u16, bool); 18] = [
        ("src", 1, true),
        ("src/main", 2, true),
        ("src/main/java", 3, true),
        ("src/main/java/dev", 4, true),
        ("src/main/java/dev/kova", 5, true),
        ("src/main/java/dev/kova/demo", 6, true),
        (WELCOME_DOCUMENT_PATH, 7, false),
        ("src/main/java/dev/kova/demo/OrderApp.java", 7, false),
        ("src/main/java/dev/kova/demo/OrderService.java", 7, false),
        ("src/test", 2, true),
        ("src/test/java", 3, true),
        ("src/test/java/OrderServiceTest.java", 4, false),
        ("http", 1, true),
        ("http/orders.http", 2, false),
        ("build", 1, true),
        ("build.gradle.kts", 1, false),
        ("settings.gradle.kts", 1, false),
        ("kova.toml", 1, false),
    ];
    let mut nodes = Vec::with_capacity(entries.len() + 1);
    nodes.push(ProjectNode {
        node_id: 0,
        path: PathBuf::new(),
        name: "kova-orders".to_owned(),
        depth: 0,
        kind: ProjectNodeKind::Directory { expanded: true },
        is_kova_config: false,
        is_root: true,
        root_path_hint: Some("~/projects/kova-orders".to_owned()),
        is_git_ignored: false,
        is_read_only: false,
        icon_kind: FileIconKind::Generic,
    });
    for (idx, (path, depth, is_dir)) in entries.iter().enumerate() {
        let path_buf = PathBuf::from(path);
        let name = file_title(&path_buf);
        nodes.push(ProjectNode {
            node_id: idx as u64 + 1,
            kind: if *is_dir {
                ProjectNodeKind::Directory {
                    expanded: name != "build",
                }
            } else {
                ProjectNodeKind::File {
                    lang_hint: lang_hint_for(&name).to_owned(),
                }
            },
            is_kova_config: name == "kova.toml",
            icon_kind: file_icon_kind_for(&name),
            path: path_buf,
            name,
            depth: *depth,
            is_root: false,
            root_path_hint: None,
            is_git_ignored: false,
            is_read_only: false,
        });
    }
    nodes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_starts_project_unless_a_run_configuration_is_selected() {
        assert_eq!(play_target(None, 0), None);
        assert_eq!(play_target(None, 3), None, "configs alone do not hijack ▶");
        assert_eq!(play_target(Some(LastRunTarget::RunConfig(1)), 3), Some(1));
        assert_eq!(
            play_target(Some(LastRunTarget::RunConfig(4)), 3),
            None,
            "stale config index falls back to the project run"
        );
    }

    #[test]
    fn http_env_root_prefers_project_root() {
        let root = Path::new("/work/orders");
        assert_eq!(
            http_env_root(Some(root), Some(Path::new("api/users.http"))),
            Some(root.to_path_buf())
        );
        assert_eq!(http_env_root(None, Some(Path::new("api/users.http"))), None);
        assert_eq!(http_env_root(None, None), None);
    }

    #[test]
    fn startup_metrics_formats_summary_and_evaluates_budgets() {
        let mut metrics = StartupMetrics::new();
        assert_eq!(metrics.format_start_label(), "Start: -- ms");
        assert_eq!(metrics.format_rss_label(), "-- MiB");
        assert!(!metrics.is_within_budgets());

        metrics.record_first_frame(Duration::from_millis(48), Some(42 * 1024 * 1024));
        assert_eq!(metrics.cold_start_within_budget, Some(true));
        assert_eq!(metrics.rss_within_budget, Some(true));
        assert!(metrics.is_within_budgets());
        assert_eq!(metrics.format_start_label(), "Start: 48 ms");
        assert_eq!(metrics.format_rss_label(), "42.0 MiB");
        assert_eq!(
            metrics.format_summary(),
            format!("Start: 48 ms | 42.0 MiB | {}", metrics.backend_name)
        );
        let probe = metrics.format_probe_line();
        assert!(probe.contains("cold_start_ms=48.00"));
        assert!(probe.contains("rss_bytes=44040192"));
        assert!(probe.contains("within_budget=true"));
    }

    #[test]
    fn startup_metrics_flags_budget_violations() {
        let mut metrics = StartupMetrics::new();
        metrics.record_first_frame(Duration::from_millis(120), Some(150 * 1024 * 1024));
        assert_eq!(metrics.cold_start_within_budget, Some(false));
        assert_eq!(metrics.rss_within_budget, Some(false));
        assert!(!metrics.is_within_budgets());

        let mut missing_rss = StartupMetrics::new();
        missing_rss.record_first_frame(Duration::from_millis(50), None);
        assert_eq!(missing_rss.cold_start_within_budget, Some(true));
        assert_eq!(missing_rss.rss_within_budget, None);
        assert!(!missing_rss.is_within_budgets());
    }

    #[test]
    fn helpers_format_branch_breadcrumbs_and_languages() {
        assert_eq!(
            parse_git_head(
                "ref: refs/heads/feat/KOVA-025
"
            )
            .as_deref(),
            Some("KOVA-025")
        );
        assert_eq!(
            parse_git_head("0123456789abcdef").as_deref(),
            Some("0123456 (detached)")
        );
        assert_eq!(
            breadcrumb_label(Path::new("src/main/java/dev/App.java")),
            "src › … › java › dev"
        );
        assert_eq!(breadcrumb_label(Path::new("http/orders.http")), "http");
        assert_eq!(language_label(Path::new("kova.toml")), "TOML");
        assert_eq!(language_label(Path::new("application.yml")), "YAML");
        assert_eq!(language_label(Path::new("pom.xml")), "XML");
        assert_eq!(language_label(Path::new("schema.xsd")), "XML");
        assert_eq!(language_label(Path::new("build.gradle")), "Groovy");
        assert_eq!(language_label(Path::new("build.gradle.kts")), "Kotlin");
        assert_eq!(language_label(Path::new("Script.groovy")), "Groovy");
        assert_eq!(language_label(Path::new("schema.sql")), "SQL");
        assert_eq!(language_label(Path::new("migrations.DDL")), "SQL");
        assert_eq!(language_label(Path::new("queries.psql")), "SQL");
        assert_eq!(language_label(Path::new("analytics.HQL")), "SQL");
        assert_eq!(language_label(Path::new("README.md")), "Markdown");
        assert_eq!(language_label(Path::new("docs/SPEC.markdown")), "Markdown");
        assert_eq!(language_label(Path::new("notes.txt")), "Text");
        assert_eq!(
            resolve_markdown_relative_path(
                Some(Path::new("docs/guide/intro.md")),
                Path::new("../SPEC.md"),
            ),
            Some(PathBuf::from("docs/SPEC.md"))
        );
        assert_eq!(
            resolve_markdown_relative_path(
                Some(Path::new("README.md")),
                Path::new("./docs/API.md"),
            ),
            Some(PathBuf::from("docs/API.md"))
        );
        assert_eq!(
            resolve_markdown_relative_path(
                Some(Path::new("docs/intro.md")),
                Path::new("../../secret.txt"),
            ),
            None
        );
        assert_eq!(
            resolve_markdown_relative_path(Some(Path::new("README.md")), Path::new("/etc/passwd")),
            None
        );
        assert_eq!(file_title(Path::new("a/b/C.java")), "C.java");

        assert_eq!(line_comment_prefix(Some(Path::new("app.YML"))), "#");
        assert_eq!(line_comment_prefix(Some(Path::new("build.gradle"))), "//");
        assert_eq!(line_comment_prefix(Some(Path::new("schema.sql"))), "--");
        assert_eq!(line_comment_prefix(Some(Path::new("V1.DDL"))), "--");
        assert_eq!(line_comment_prefix(Some(Path::new("query.psql"))), "--");
        assert_eq!(line_comment_prefix(Some(Path::new("etl.hql"))), "--");
        assert_eq!(
            block_comment_delimiters(Some(Path::new("pom.XML"))),
            ("<!--", "-->")
        );
        assert_eq!(
            block_comment_delimiters(Some(Path::new("schema.xsd"))),
            ("<!--", "-->")
        );
        assert_eq!(
            block_comment_delimiters(Some(Path::new("Script.groovy"))),
            ("/*", "*/")
        );
        assert_eq!(
            block_comment_delimiters(Some(Path::new("schema.sql"))),
            ("/*", "*/")
        );
        assert_eq!(file_search_icon("application.yml"), "Y");
        assert_eq!(file_search_icon("pom.xml"), "<>");
        assert_eq!(file_search_icon("build.gradle"), "G");
        assert_eq!(file_search_icon("schema.sql"), "DB");
        assert_eq!(file_search_icon("analytics.HQL"), "DB");
        assert_eq!(
            file_search_icon("README.md"),
            SearchEntryKind::File.default_icon()
        );
    }

    #[test]
    fn demo_project_has_no_idea_dir_and_highlights_kova_toml() {
        let tree = ProjectTreeModel::from_nodes(demo_project_nodes());
        let rows = tree.visible_rows();
        assert!(
            rows.iter()
                .any(|n| n.path == Path::new(WELCOME_DOCUMENT_PATH))
        );
        assert!(rows.iter().any(|n| n.is_kova_config));
        assert!(rows.iter().all(|n| n.name != ".idea"));
    }

    #[test]
    fn analysis_extracts_structure_and_syntax_problems_off_thread_ready() {
        let snapshot = Buffer::from_text(
            "public class Broken {
    void run( {
}
",
        )
        .snapshot();
        let result = analyze_document(None, SyntaxLanguage::Java, &snapshot, "Broken.java");
        assert!(result.engine.is_some());
        assert!(result.structure.items().iter().any(|s| s.name == "Broken"));
        assert_ne!(result.problems.len(), 0);
        assert!(
            result
                .problems
                .iter()
                .all(|p| p.file == "Broken.java" && p.line >= 1)
        );

        let ok = Buffer::from_text(
            "class Ok { void run() {} }
",
        )
        .snapshot();
        let reused = analyze_document(result.engine, SyntaxLanguage::Java, &ok, "Ok.java");
        assert_eq!(reused.problems.len(), 0);
        assert!(reused.structure.items().iter().any(|s| s.name == "run"));

        let yaml_snap = Buffer::from_text("server:\n  port: 8080\n").snapshot();
        let yaml_res = analyze_document(reused.engine, SyntaxLanguage::Yaml, &yaml_snap, "app.yml");
        assert_eq!(yaml_res.problems.len(), 0);
        assert!(
            yaml_res
                .structure
                .items()
                .iter()
                .any(|s| s.name == "server")
        );

        let xml_snap = Buffer::from_text("<project>\n  <name>kova</name>\n</project>\n").snapshot();
        let xml_res = analyze_document(yaml_res.engine, SyntaxLanguage::Xml, &xml_snap, "pom.xml");
        assert_eq!(xml_res.problems.len(), 0);
        assert!(
            xml_res
                .structure
                .items()
                .iter()
                .any(|s| s.name == "project")
        );

        let groovy_snap = Buffer::from_text("plugins {\n    id 'java'\n}\n").snapshot();
        let groovy_res = analyze_document(
            xml_res.engine,
            SyntaxLanguage::Groovy,
            &groovy_snap,
            "build.gradle",
        );
        assert_eq!(groovy_res.problems.len(), 0);
        assert!(
            groovy_res
                .structure
                .items()
                .iter()
                .any(|s| s.name == "plugins")
        );

        let sql_snap = Buffer::from_text(
            "CREATE TABLE users (\n    id BIGINT PRIMARY KEY,\n    email VARCHAR(255) NOT NULL\n);\n",
        )
        .snapshot();
        let sql_res = analyze_document(
            groovy_res.engine,
            SyntaxLanguage::Sql,
            &sql_snap,
            "schema.sql",
        );
        assert_eq!(sql_res.problems.len(), 0);
        assert!(sql_res.structure.items().iter().any(|s| s.name == "users"));
    }

    #[test]
    fn pane_state_tracks_markdown_view_modes_independently_per_tab_and_pane() {
        let mut left = PaneState::new(PaneId(1));
        let mut right = PaneState::new(PaneId(2));

        let readme = left.tabs.open_or_focus(
            Some(Path::new("README.md")),
            "README.md",
            language_label(Path::new("README.md")),
        );
        left.markdown_modes
            .insert(readme, MarkdownViewMode::default());
        assert_eq!(left.active_markdown_mode(), Some(MarkdownViewMode::Split));

        let notes = left.tabs.open_or_focus(
            Some(Path::new("docs/NOTES.markdown")),
            "NOTES.markdown",
            language_label(Path::new("docs/NOTES.markdown")),
        );
        left.markdown_modes
            .insert(notes, MarkdownViewMode::default());
        assert_eq!(left.active_markdown_mode(), Some(MarkdownViewMode::Split));

        assert!(left.set_markdown_mode(notes, MarkdownViewMode::Preview));
        assert_eq!(left.active_markdown_mode(), Some(MarkdownViewMode::Preview));

        let java = left.tabs.open_or_focus(
            Some(Path::new("src/App.java")),
            "App.java",
            language_label(Path::new("src/App.java")),
        );
        assert_eq!(left.active_markdown_mode(), None);
        assert!(!left.set_markdown_mode(java, MarkdownViewMode::Editor));

        left.tabs.select_tab(readme);
        assert!(left.set_markdown_mode(readme, MarkdownViewMode::Editor));
        assert_eq!(left.active_markdown_mode(), Some(MarkdownViewMode::Editor));

        left.tabs.select_tab(notes);
        assert_eq!(left.active_markdown_mode(), Some(MarkdownViewMode::Preview));

        let right_readme = right.tabs.open_or_focus(
            Some(Path::new("README.md")),
            "README.md",
            language_label(Path::new("README.md")),
        );
        right
            .markdown_modes
            .insert(right_readme, MarkdownViewMode::default());
        assert_eq!(right.active_markdown_mode(), Some(MarkdownViewMode::Split));

        left.remove_tab_state(notes);
        assert!(!left.markdown_modes.contains_key(&notes));
    }

    #[test]
    fn load_run_configurations_auto_discovers_package_json_scripts_without_overwriting_kova_toml() {
        let root = std::env::temp_dir().join(format!(
            "kova-ui-pkg-scripts-run-configs-{}",
            std::process::id()
        ));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("create tempdir");
        std::fs::write(
            root.join("package.json"),
            r#"{
                "name": "web",
                "scripts": {
                    "lint": "eslint .",
                    "build": "vite build",
                    "dev": "vite",
                    "test": "vitest"
                },
                "dependencies": { "react": "^19.0.0" }
            }"#,
        )
        .expect("write package.json");
        std::fs::write(root.join("pnpm-lock.yaml"), "").expect("write pnpm lock");

        let configs = load_run_configurations(&root).expect("load configs");
        let names: Vec<&str> = configs.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["pnpm dev", "pnpm build", "pnpm test", "pnpm lint"]);
        assert!(configs.iter().all(|c| c.kind == RunConfigKind::NodeScript));
        assert_eq!(configs[0].task.as_deref(), Some("dev"));
        std::fs::remove_dir_all(&root).expect("cleanup tempdir");
    }

    #[test]
    fn load_run_configurations_discovers_single_and_multi_module_backend_and_frontend_goals() {
        let root = std::env::temp_dir().join(format!(
            "kova-ui-fullstack-run-configs-{}",
            std::process::id()
        ));
        drop(std::fs::remove_dir_all(&root));
        let frontend = root.join("customer360-crm-frontend");
        std::fs::create_dir_all(&frontend).expect("create frontend dir");
        std::fs::write(
            frontend.join("package.json"),
            r#"{
                "name": "crm-frontend",
                "scripts": { "dev": "vite", "build": "vite build", "test": "vitest" },
                "dependencies": { "react": "^19.0.0" }
            }"#,
        )
        .expect("write frontend package.json");
        std::fs::write(frontend.join("pnpm-lock.yaml"), "").expect("write pnpm lock");

        // Even with only 1 sub-module present, its goals must be discovered.
        let single_configs = load_run_configurations(&root).expect("single submodule configs");
        let single_names: Vec<&str> = single_configs.iter().map(|c| c.name.as_str()).collect();
        assert!(
            single_names.contains(&"customer360-crm-frontend · pnpm dev"),
            "expected single frontend submodule dev script, got {single_names:?}"
        );
        assert_eq!(
            single_configs[0].working_dir.as_deref(),
            Some("customer360-crm-frontend")
        );

        // Adding a Spring Boot Maven backend sub-module exposes both backend and frontend goals.
        let backend = root.join("customer360-crm-api");
        std::fs::create_dir_all(&backend).expect("create backend dir");
        std::fs::write(
            backend.join("pom.xml"),
            "<project><dependencies><dependency><artifactId>spring-boot-starter-web</artifactId></dependency></dependencies></project>",
        )
        .expect("write pom.xml");

        let full_configs = load_run_configurations(&root).expect("multi submodule configs");
        let full_names: Vec<&str> = full_configs.iter().map(|c| c.name.as_str()).collect();
        assert!(full_names.contains(&"customer360-crm-api · spring-boot:run"));
        assert!(full_names.contains(&"customer360-crm-api · test"));
        assert!(full_names.contains(&"customer360-crm-api · package"));
        assert!(full_names.contains(&"customer360-crm-frontend · pnpm dev"));
        assert!(full_names.contains(&"customer360-crm-frontend · pnpm build"));

        std::fs::remove_dir_all(&root).expect("cleanup tempdir");
    }

    #[test]
    fn readonly_sql_guardrail_and_whole_word_rename_work_safely() {
        assert!(is_readonly_sql("SELECT * FROM orders LIMIT 10;"));
        assert!(is_readonly_sql("WITH cte AS (SELECT 1) SELECT * FROM cte"));
        assert!(is_readonly_sql("EXPLAIN ANALYZE SELECT id FROM users"));
        assert!(!is_readonly_sql("DELETE FROM orders WHERE id = 1"));
        assert!(!is_readonly_sql("DROP TABLE users"));
        assert!(!is_readonly_sql(
            "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x"
        ));
        assert!(!is_readonly_sql("   "));

        let (renamed, count) =
            replace_whole_word("fn foo(foo_bar: i32) { foo(foo_bar); }", "foo", "baz");
        assert_eq!(count, 2);
        assert_eq!(renamed, "fn baz(foo_bar: i32) { baz(foo_bar); }");
        assert_eq!(
            format_editor_selection_mention(Path::new("src/App.tsx"), 42, 42),
            "@src/App.tsx:42 "
        );
        assert_eq!(
            format_editor_selection_mention(Path::new("src/App.tsx"), 42, 68),
            "@src/App.tsx:42-68 "
        );
        assert_eq!(
            extract_symbol_declaration("public class OrderService extends Base {"),
            Some(("class", "OrderService", 14))
        );
        assert_eq!(
            find_whole_word_column("let x = foo(foo_bar);", "foo"),
            Some(9)
        );
    }
}
