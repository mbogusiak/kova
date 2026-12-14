//! `kova_core` — project model, Actions, `JetBrains` keymap and modal Vim engine.
//!
//! This crate belongs to the **Headless Core**: it must compile and pass its
//! tests without any windowing or GPU dependency (enforced by KOVA-003).

pub mod action;
pub mod builtin_actions;
pub mod completion;
pub mod context;
pub mod diagnostics;
pub mod hover;
pub mod keymap;
pub mod markdown;
pub mod navigation;
pub mod parameter_info;
pub mod perf;
pub mod port_registry;
pub mod project;
pub mod quick_fix;
pub mod refactor;
pub mod sql_console;
pub mod vim;

pub use action::{
    ActionCategory, ActionDescriptor, ActionError, ActionId, ActionRegistry, ActionSource,
};
pub use builtin_actions::{
    builtin_action_ids, builtin_action_registry, builtin_action_registry_ref,
    register_builtin_actions,
};
pub use completion::{
    CompletionContext, CompletionProposal, CompletionProposalKind, CompletionSeparator,
    CompletionSource, CompletionTextEdit, CompletionTriggerKind, LocalCompletionResult,
    RankedProposal, ReceiverAccessKind, ReceiverTarget, extract_completion_context,
    filter_and_rank_proposals, resolve_local_completion, score_completion_match,
    should_auto_trigger_completion,
};
pub use context::{ContextExpr, ContextExprError, ContextState, FocusContext, FocusStack};
pub use diagnostics::{
    DEFAULT_MAX_LOCAL_DIAGNOSTICS, DiagnosticHighlightKind, DiagnosticSeverity, DiagnosticSource,
    EditorDiagnostic, LocalAnalysisContext, NoopSymbolTypeResolver, SymbolTypeResolver,
    analyze_local_diagnostics, diagnostic_ranges_overlap, merge_document_diagnostics,
};
pub use hover::{
    HoverDocOrigin, HoverDocTrigger, HoverJavadoc, HoverJumpTarget, HoverQuickDoc,
    HoverSignatureSpan, HoverSignatureTokenKind, HoverSymbolKind, LocalHoverDocResult,
    clean_inline_javadoc, parse_doc_comment, parse_lsp_hover_markdown, resolve_local_hover_doc,
    resolve_workspace_module_name, tokenize_signature,
};
pub use keymap::{
    BindingRule, BindingTarget, KeyChord, KeyCode, KeyDispatch, KeyStep, KeyStroke,
    KeymapDiagnostic, KeymapDiagnosticKind, KeymapLayer, KeymapLayerKind, KeymapParseError,
    KeymapPresetMode, KeymapResolver, KeymapSession, ModifierTap, ModifierTapDetector, Modifiers,
    Platform, build_effective_keymap, jetbrains_keymap_layer, jetbrains_keymap_layer_ref, presets,
};
pub use markdown::{
    InlineSpan, ListItem, ListMarkerKind, MarkdownBlock, MarkdownDocument, MarkdownViewMode,
    TableAlignment, TableBlock, is_markdown_path, parse_markdown,
};
pub use navigation::{
    ExternalTargetCandidates, NavLocation, NavigationHistory, ResolvedLocation, SourceLanguageKind,
    SymbolQuery, extract_symbol_query, navigable_identifier_at_byte,
    resolve_external_fqcn_candidates, resolve_local_definition,
};
pub use parameter_info::{
    CallSiteContext, NO_PARAMETERS_LABEL, ParameterInfoSignature, ParameterSpec,
    completion_context_for_qualifier, extract_call_site, matching_close_paren_at,
    parse_signature_params, parse_signature_params_with_flags, resolve_call_receiver_target,
    resolve_local_parameter_info, resolve_local_parameter_info_with_options,
};
pub use port_registry::{
    DEFAULT_PORT_OFFSET_ENV_VAR, ListeningEndpoint, PortConflictError, PortLifecycleState,
    PortOffsetConfig, PortReservation, PortReservationRequest, WorktreePortBadge,
    WorktreePortRegistry,
};
pub use project::{
    ActiveProject, ActiveWorkspaceContext, BuildCommandOptions, BuildSystemKind, BuildToolCommand,
    BuildToolKind, BuildToolProject, BuildTreeNode, CursorScrollState, DEFAULT_MAX_ENTRIES,
    EditorDocumentKey, EditorDocumentMode, EditorTabKind, MAX_RECENT_FILES,
    MAX_RECENT_PROJECTS_IN_MENU, MAX_RECENT_WORKSPACES, ModuleRole, NodePackageManager,
    NodeScriptLaunchSpec, OpenTabState, PackageJsonScript, Project, ProjectError, ProjectFileEntry,
    ProjectGeneration, ProjectId, ProjectMetadata, ProjectNode, ProjectNodeId, ProjectNodeKind,
    ProjectPhase, ProjectScanOptions, ProjectTree, ProjectWorkspace, RecentProject,
    RecentProjectsStore, RecentWorkspaceEntry, RecentWorkspaces, SESSION_SCHEMA_VERSION,
    SessionLayoutState, WORKSPACE_CONTEXTS_SCHEMA_VERSION, WorkspaceContexts, WorkspaceModule,
    WorkspaceSession, WorktreeContextKey, WorktreeId, WorktreeWorkspace, build_node_script_launch,
    build_tool_command, detect_build_tool, detect_node_dev_base_port, discover_workspace_modules,
    distinct_module_stacks, gradle_debug_command, gradle_test_command, is_dev_server_script,
    is_monorepo, load_recent_workspaces, load_workspace_contexts, load_workspace_session,
    load_workspace_session_or_default, merge_gradle_live_tasks, module_for_path,
    parse_build_tool_project, parse_gradle_tasks_output, parse_package_json_scripts,
    parse_package_json_scripts_from_str, project_display_name, record_recent_workspace,
    resolve_build_tool_root, resolve_jvm_module_root, resolve_module_root_for_markers,
    save_recent_workspaces, save_workspace_contexts, save_workspace_session, scan_project,
    stack_label_for_build_system,
};
pub use quick_fix::{
    QuickFixCandidate, QuickFixContext, QuickFixItem, QuickFixKind, QuickFixPreview,
    QuickFixResolver, compose_quick_fix_edits, extract_quick_fix_context,
};

pub use refactor::{
    RefactorError, RefactorKind, RefactorMenuItem, RefactorPlan, RefactorRequest, plan_refactor,
    refactor_menu,
};
pub use sql_console::{
    ConsoleDropdownKind, DEFAULT_MAX_HISTORY, ExecutionState, QueryConsoleId, QueryConsoleState,
    QueryHistoryEntry, QueryHistoryFilter, QueryHistoryScope, QueryHistoryStore, QueryOutcome,
    SqlAliasBinding, SqlClauseContext, SqlColumnMeta, SqlCompletionAnalysis, SqlCompletionResult,
    SqlDialect, SqlExecutionTarget, SqlFunctionMeta, SqlSchemaCatalog, SqlStatementSpan,
    SqlTableKind, SqlTableMeta, TransactionMode, analyze_sql_completion_context,
    is_inside_sql_comment_or_string, parse_sql_statements, resolve_execution_target,
    resolve_sql_completion, statement_at_cursor,
};
pub use vim::{
    KeyConflictPolicy, Register, VimCursorShape, VimEngine, VimKey, VimMode, VimOutcome, VimStatus,
};

/// Name of this crate as declared in its `Cargo.toml`.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::CRATE_NAME;

    #[test]
    fn crate_name_matches_manifest() {
        assert_eq!(CRATE_NAME, "kova_core");
    }

    #[test]
    fn inherits_workspace_license() {
        assert_eq!(env!("CARGO_PKG_LICENSE"), "MIT OR Apache-2.0");
    }
}
