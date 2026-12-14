//! `kova_ui` — GPUI presentation components: `IntelliJ` New UI dock, Focus/Tiling layout, editor and settings.
//!
//! GPU presentation layer (GPUI) — one of the only two crates allowed to depend
//! on windowing (`kova_ui` and `kova_app`).

pub mod agent_handoff;
pub mod app_menu;
pub mod controls;
pub mod database;
pub mod debugger;
pub mod diagnostics;
pub mod dock;
pub mod document;
pub mod editor;
pub mod git;
pub mod http_runner;
pub mod keymap;
pub mod markdown_preview;
pub mod mini_herdr;
pub mod plugin_ui;
pub mod search;
pub mod settings;
pub mod shell;
pub mod terminal;
pub mod test_runner;
pub mod theme;

pub use agent_handoff::{
    AgentHandoffCommand, AgentHandoffKeyOutcome, AgentHandoffModalModel, AgentHandoffResult,
    AgentHandoffSink, DebugStateInput, DebugStatePayload, HandoffDebugFrame, HandoffDebugVariable,
    HandoffMode, HandoffPayload, HandoffPayloadKind, MAX_DEBUG_CONSOLE_LINES,
    MAX_HANDOFF_LOG_BYTES, MAX_HANDOFF_LOG_LINES, REDACTED_PLACEHOLDER, RunFailureInput,
    RunFailurePayload, bound_log_tail, is_handoff_secret_env_key, redact_command_args,
    redact_env_map, redact_handoff_text,
};
pub use database::{
    AddDataSourceModal, AddSourceField, AddSourceKeyOutcome, AddSourceTab, ColumnMeta,
    ConnectionStatus, ConnectionTestError, ConnectionTestSuccess, DEFAULT_PREVIEW_ROW_LIMIT,
    DataGridAction, DataGridState, DataSourceConfig, DataSourceId, DataSourceSecrets,
    DataSourceSummary, DatabaseCommand, DatabaseCommandSink, DatabaseEvent, DatabaseExplorerModel,
    DatabaseResultsModel, DbCategoryKind, DbEngine, DbNodeKey, DbObjectKind, DbResultAgentKind,
    DbResultAgentPayload, DbResultAgentSink, DbTreeKeyOutcome, DbTreeRow, DbTreeRowKind, DbValue,
    DmlCommitSuccess, DmlKind, EditBlockedReason, Editability, EditableTableRef, EnvironmentTag,
    ExportDestination, ExportFormat, ExportOptions, ExportScope, FilterMode, FilterState,
    ForeignKeyRef, FunctionMeta, GridColumnMeta, GridRowRef, IndexMeta, InsertedRow, InspectorMode,
    LoadState, ModalMode, NullRepr, ParameterizedStatement, PasswordStorage, PendingChanges,
    PlaceholderKind, QueryConsoleId, QueryOutcome, RefreshScope, ResultSetPage, ResultTabState,
    SchemaMeta, SchemaObjects, SecretRef, SequenceMeta, SortDirection, SortSpec, SqlErrorInfo,
    SqlErrorSnippet, SqlParam, SqlSnippetLine, SshAuthMethod, SshTunnelConfig, SslConfig, SslMode,
    TableMeta, TestConnectionState, ValueInspectorState, ViewMeta, build_db_result_agent_payload,
    build_dml_batch, export_csv, export_json, export_markdown, export_rows, export_sql_insert,
    export_tsv, extract_error_snippet, format_hex_dump, format_preview_sql, minify_json,
    pretty_print_json, redact_db_value_for_column, redact_sql_values, write_export_to_path,
};
pub use debugger::{
    BreakpointIcon, BreakpointSpec, DebugCommand, DebugCommandSink, DebugFrameReference,
    DebugLaunchRequest, DebugStateHandoffRequest, DebugStateHandoffSink, DebugStep,
    DebugTargetKind, DebugUpdate, DebugVariableReference, DebuggerModel, DebuggerStatus,
    EvaluateTarget, FrameItem, ThreadItem, VariableItem,
};
pub use dock::{
    BadgeVariant, BottomPanelModel, BottomTab, BuildLogKind, BuildLogLine, BuildRunStatus,
    DockLayoutState, DockSide, DockToolId, FileIconKind, FocusedRegion, LeftPanelMode,
    LspStatusIndicator, LspStatusState, PROJECT_BADGE_SIZE_PX, PROJECT_RAIL_WIDTH_PX,
    PROJECT_TILE_SIZE_PX, PaneId, PaneRect, PinnedChangedFilesModel, PortBadgeViewModel,
    ProblemEntry, ProblemRow, ProblemSeverity, ProjectHealthStatus, ProjectNode, ProjectNodeKind,
    ProjectRailEntry, ProjectRailModel, ProjectRailTooltip, ProjectRailTooltipSummary,
    ProjectTreeModel, PullMainState, ReadOnlyTreeRootKind, RunDebugActionAvailability,
    RunDebugWidgetAction, STATUSBAR_HEIGHT_PX, SplitAxis, SplitTree, StatusBarContextSnapshot,
    StatusBarPortState, StatusBarState, StructureModel, StructureSymbolItem, TITLEBAR_HEIGHT_PX,
    TabBarRunContext, TabBarRunWidgetModel, TabGroupModel, TabId, TabItem, TreeActivation,
    VimModeBadge, WORKTREE_BAR_HEIGHT_PX, WorktreeDocumentEntry, WorktreeEditorManager,
    WorktreeEditorState, format_breadcrumb_label, is_node_modules_dts_path, is_read_only_tree_path,
    read_only_root_kind,
};
pub use document::{
    CompletionOutcome, CompletionRequest, CompletionSink, DefinitionOutcome, DefinitionRequest,
    DefinitionSink, DefinitionTargetKind, DocumentState, HoverDocOutcome, HoverDocRequest,
    HoverDocSink, LocalAnalysisRequest, LocalAnalysisSink, ParameterInfoOutcome,
    ParameterInfoRequest, ParameterInfoSink, QuickFixExecuteOutcome, QuickFixExecuteRequest,
    QuickFixExecuteSink, QuickFixOutcome, QuickFixRequest, QuickFixSink, SaveRequest, SaveSink,
    SaveStatus, SaveTicket, StatusKind, WorktreeDocumentKey,
};
pub use editor::hover_doc::HoverPopupState;
pub use editor::parameter_info::ParameterInfoState;
pub use editor::quick_fix::QuickFixPopupState;
pub use editor::shared::SharedBuffer;
pub use editor::{
    EditorDiagnostic, EditorEvent, EditorView, JsxTagPair, is_go_to_def_modifiers,
    jsx_auto_close_tag, jsx_find_matching_tag_range, supports_jsx_tags,
};
pub use git::{
    AiCommitMessageRequest, AiCommitMessageSink, BatchReviewDiffSnapshot, BatchReviewDraft,
    BatchReviewError, BatchReviewFile, BatchReviewHandoffOutcome, BatchReviewHandoffPayload,
    BatchReviewHostCommand, BatchReviewHostSink, BatchReviewStepperSnapshot, BatchReviewStore,
    BatchReviewWorktreeState, CheckState, CommitPanel, CommitPanelEvent, CommitPanelModel,
    DEFAULT_EXCERPT_CONTEXT_LINES, DiffRowAnchor, DiffSide, DiffSource, EditorGitState,
    GitLogEvent, GitLogModel, GitLogPanel, NewReviewComment, RemappedRange, ReviewComment,
    ReviewCommentId, ReviewLineRange, StageOp, extract_diff_excerpt, format_handoff_payload,
    merge_tab_key, merge_tab_key_for_worktree, remap_range_after_diff, row_to_review_anchor,
    sanitize_handoff_text,
};
pub use markdown_preview::{MarkdownPreviewEvent, MarkdownPreviewView};
pub use mini_herdr::{
    AnsiColor, AnsiLine, AnsiSpan, AnsiStyle, BlockedDecision, BlockedPromptState,
    DetectedFileLink, FileLinkError, MentionCandidate, MentionContext, MentionDbSource,
    MentionKind, MentionPopupState, MentionResolutionError, MentionTrigger, MiniHerdrHostCommand,
    MiniHerdrHostSink, MiniHerdrLaunchItem, MiniHerdrPaneId, MiniHerdrPaneState,
    MiniHerdrPanelModel, MiniHerdrSessionView, MiniHerdrSplitMode, MiniHerdrTabKind,
    MiniHerdrWorktreeState, ResolvedFileLink, ResolvedMention, apply_mention_completion,
    build_db_mention_sources, complete_mentions, detect_file_links, extract_mentions_from_text,
    find_active_mention_trigger, parse_ansi_output, resolve_file_line_in_worktree,
    resolve_mention_in_context, resolve_path_and_line_in_worktree, strip_ansi_codes,
};
pub use plugin_ui::{PluginToolWindow, PluginUiEventSink};
pub use settings::{
    ConfigModalError, ConfigModalErrorKind, ConfigSaveOutcome, ConfigTomlModal,
    render_config_toml_modal,
};
pub use shell::{
    AddProjectField, AddProjectKeyOutcome, AddProjectModal, AddProjectPreview,
    AddProjectSourceMode, AddProjectSubmit, BUILD_TOOLS_ACTION_TITLE, BUILD_TOOLS_TAB_KEY,
    BUILD_TOOLS_TAB_TITLE, BlockedQueueItem, BlockedQueueKeyOutcome, BlockedQueueModel,
    BlockedQueueSnapshot, BuildEvent, BuildRunRequest, BuildRunSink, BuildToolRow,
    BuildToolsEntryPoint, BuildToolsState, CancelRunKind, CancelRunRequest, CancelRunSink,
    FinishActionKind, FinishActionState, FinishConfirmation, FinishMenuModel,
    FinishOperationResult, FinishOutcome, IpcDataSourceItem, IpcDebugFrame, IpcDebugState,
    IpcDebugVariable, IpcDiagnosticItem, IpcReviewComment, IpcRunConfigItem, IpcSymbolMatch,
    IpcWorkspaceState, IpcWorktreeItem, MAX_WORKTREE_PORT_OFFSET, NewEntryKind, NewItemKeyOutcome,
    NewProjectItemState, NewTaskField, NewTaskKeyOutcome, NewTaskWorktreeModal, OpenProjectButton,
    OpenProjectDirtyEntry, OpenProjectKeyOutcome, OpenProjectModal, OpenProjectModalMode,
    OpenProjectRequestOutcome, PendingProjectSwitch, ProjectDropdownAction,
    ProjectDropdownKeyOutcome, ProjectDropdownModel, ProjectDropdownRow, ProjectHostCommand,
    ProjectHostSink, ProjectRunRequest, ProjectRunSink, RestoredSessionTab, StartupMetrics,
    SwitchProjectError, SwitchProjectMode, UpdateBannerAction, UpdateFailureKind,
    UpdateHostCommand, UpdateHostSink, UpdateKeyOutcome, UpdateModalButton, UpdateModalModel,
    UpdateUiState, WorkspaceShell, WorktreeAccentSlot, WorktreeAgentStatus, WorktreeBarItem,
    WorktreeBarLayoutMetrics, WorktreeBarSnapshot, WorktreeHostCommand, WorktreeHostSink,
    WorktreeItemMenuAction, WorktreeTopBarModel, canonicalize_or_raw, create_project_item_on_disk,
    format_bytes, inspect_project_preview, is_run_debug_handoff_eligible,
    open_build_tools_in_center_tabs, paths_match, render_add_project_modal,
    resolve_new_task_project_id, stack_display_label,
};
pub use terminal::{TerminalDock, TerminalLaunch, TerminalView};
pub use test_runner::{TestRunRequest, TestRunSink, TestRunnerAction, TestRunnerModel};
pub use theme::{KovaTheme, ThemeState, apply_live_theme, hsla_from_rgba, rgba_to_gpui};

/// Name of this crate as declared in its `Cargo.toml`.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::CRATE_NAME;

    #[test]
    fn crate_name_matches_manifest() {
        assert_eq!(CRATE_NAME, "kova_ui");
    }

    #[test]
    fn inherits_workspace_license() {
        assert_eq!(env!("CARGO_PKG_LICENSE"), "MIT OR Apache-2.0");
    }
}
