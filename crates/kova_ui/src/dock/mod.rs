//! `IntelliJ` New UI Islands dockable shell models and state.
//!
//! All state models in this module are pure headless Rust structures that can
//! be unit-tested without a GPUI window or GPU context.

pub mod bottom_panel;
pub mod focus;
pub mod layout;
pub mod project_icons;
pub mod project_rail;
pub mod project_tree;
pub mod split;
pub mod status_bar;
pub mod structure;
pub mod tabs;
pub mod tool_icons;
pub mod worktree_editor;

pub use bottom_panel::{
    BottomPanelModel, BottomTab, BuildLogKind, BuildLogLine, BuildRunStatus, ProblemEntry,
    ProblemRow, ProblemSeverity,
};
pub use focus::{
    Direction, DockRestoreSnapshot, FocusModeVariant, FocusTilingController, FocusToggle,
    LayoutDensity, LayoutRect, STATUSBAR_HEIGHT_PX, TITLEBAR_HEIGHT_PX, WORKTREE_BAR_HEIGHT_PX,
    compute_region_rects, find_neighbor_pane, region_visible,
};
pub use layout::{
    DockLayoutState, DockSide, DockToolId, FocusedRegion, LEFT_STRIPE_BOTTOM_TOOLS,
    LEFT_STRIPE_TOP_TOOLS, RIGHT_STRIPE_BOTTOM_TOOLS, RIGHT_STRIPE_TOP_TOOLS,
};
pub use project_icons::{
    ProjectIconPalette, render_build_hammer_icon, render_chevron, render_collapse_all_icon,
    render_expand_all_icon, render_file_icon, render_folder_icon, render_header_chevron,
    render_hide_icon, render_kova_brand_icon, render_locate_file_icon, render_new_item_icon,
    render_options_icon, render_run_play_icon, render_run_tests_icon, render_stop_icon,
};
pub use project_rail::{
    LeftPanelMode, PROJECT_BADGE_SIZE_PX, PROJECT_RAIL_WIDTH_PX, PROJECT_SIDEBAR_EXPANDED_WIDTH_PX,
    PROJECT_TILE_SIZE_PX, ProjectHealthStatus, ProjectRailEntry, ProjectRailModel,
    ProjectRailTooltip, ProjectRailTooltipSummary, render_add_project_icon, render_project_tile,
    render_project_tile_with_blocked,
};
pub use project_tree::{
    FileIconKind, PinnedChangedFilesModel, ProjectNode, ProjectNodeKind, ProjectTreeModel,
    ReadOnlyTreeRootKind, TreeActivation, file_icon_kind_for, format_tilde_path,
    is_node_modules_dts_path, is_read_only_tree_path, read_only_root_kind,
};
pub use split::{PaneId, PaneRect, SplitAxis, SplitTree};
pub use status_bar::{
    BadgeVariant, LspStatusIndicator, LspStatusState, PullMainState, StatusBarContextSnapshot,
    StatusBarPortState, StatusBarState, VimModeBadge,
};
pub use structure::{StructureModel, StructureSymbolItem};
pub use tabs::{TabGroupModel, TabId, TabItem};
pub use tool_icons::{ToolStripeTooltip, render_tool_icon, stripe_icon_color};
pub use worktree_editor::{
    PortBadgeViewModel, RunDebugActionAvailability, RunDebugWidgetAction, TabBarRunContext,
    TabBarRunWidgetModel, WorktreeDocumentEntry, WorktreeEditorManager, WorktreeEditorState,
    format_breadcrumb_label,
};
