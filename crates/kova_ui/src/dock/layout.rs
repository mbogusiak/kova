//! Dock layout state, tool window identifiers, and focus tracking.

use crate::dock::project_rail::LeftPanelMode;
use crate::dock::split::PaneId;

/// Minimum width of the left dock in logical pixels.
pub const LEFT_DOCK_MIN_WIDTH_PX: f32 = 160.0;
/// Maximum width of the left dock in logical pixels.
pub const LEFT_DOCK_MAX_WIDTH_PX: f32 = 520.0;
/// Default width of the left dock in logical pixels (`256 px`, `KOVA-096`).
pub const LEFT_DOCK_DEFAULT_WIDTH_PX: f32 = 256.0;

/// Minimum width of the right dock (`Structure` / `Database`) in logical pixels.
pub const RIGHT_DOCK_MIN_WIDTH_PX: f32 = 220.0;
/// Maximum width of the right dock (`Structure` / `Database`) in logical pixels.
pub const RIGHT_DOCK_MAX_WIDTH_PX: f32 = 520.0;
/// Default width of the right dock (`Structure` / `Database`) in logical pixels.
pub const RIGHT_DOCK_DEFAULT_WIDTH_PX: f32 = 280.0;

/// Minimum height of the bottom panel in logical pixels.
pub const BOTTOM_PANEL_MIN_HEIGHT_PX: f32 = 100.0;
/// Maximum height of the bottom panel in logical pixels.
pub const BOTTOM_PANEL_MAX_HEIGHT_PX: f32 = 520.0;
/// Default height of the bottom panel in logical pixels (matches `UiSettings::bottom_panel_height`).
pub const BOTTOM_PANEL_DEFAULT_HEIGHT_PX: f32 = 210.0;

/// Identifier of a dockable tool window in the `IntelliJ` New UI Islands shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockToolId {
    /// Project file tree (`Alt+1`).
    Project,
    /// Git commit / changes tool window (`Alt+0`).
    Commit,
    /// Run output tool window (`Alt+4`).
    Run,
    /// Diagnostics / problems tool window.
    Problems,
    /// Document symbol structure outline (`Alt+7`).
    Structure,
    /// Database & Schema Explorer tool window (`⌘6` / `Alt+6`, `KOVA-067` / `KOVA-096`).
    Database,
    /// Maven / Gradle goals and tasks (`KOVA-087` / `KOVA-096`, hosted in center editor pane).
    BuildTools,
    /// Integrated terminal tool window (`Alt+F12`).
    Terminal,
    /// `JUnit` Test Runner tool window (`Alt+8`, `KOVA-040`).
    Tests,
    /// JVM Debugger tool window (`Alt+5`, `KOVA-041`).
    Debug,
    /// SQL `Database Results` data grid tool window (`Alt+3`, `KOVA-069`).
    DatabaseResults,
}

impl DockToolId {
    /// All dockable tool window identifiers in canonical order.
    pub const ALL: [Self; 11] = [
        Self::Project,
        Self::Commit,
        Self::Run,
        Self::Debug,
        Self::Problems,
        Self::Tests,
        Self::Terminal,
        Self::Structure,
        Self::Database,
        Self::BuildTools,
        Self::DatabaseResults,
    ];

    /// Returns the human-readable title of this tool window.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::Commit => "Commit",
            Self::Run => "Run",
            Self::Problems => "Problems",
            Self::Structure => "Structure",
            Self::Database => "Database",
            Self::BuildTools => "Maven / Gradle",
            Self::Terminal => "Terminal",
            Self::Tests => "Tests",
            Self::Debug => "Debug",
            Self::DatabaseResults => "Database Results",
        }
    }

    /// Returns the short badge label for the tool window stripe.
    #[must_use]
    pub const fn stripe_label(self) -> &'static str {
        match self {
            Self::Project => "PRJ",
            Self::Commit => "GIT",
            Self::Run => "RUN",
            Self::Problems => "PRB",
            Self::Structure => "STR",
            Self::Database => "DB",
            Self::BuildTools => "BLD",
            Self::Terminal => "TRM",
            Self::Tests => "TST",
            Self::Debug => "DBG",
            Self::DatabaseResults => "SQL",
        }
    }

    /// Returns the default keyboard shortcut label for this tool window.
    #[must_use]
    pub const fn shortcut(self) -> &'static str {
        match self {
            Self::Project => "Alt+1",
            Self::Commit => "Alt+0",
            Self::Run => "Alt+4",
            Self::Problems => "Alt+Shift+6",
            Self::Structure => "Alt+7",
            Self::Database => "Alt+6",
            Self::BuildTools => "Alt+M",
            Self::Terminal => "Alt+F12",
            Self::Tests => "Alt+8",
            Self::Debug => "Alt+5",
            Self::DatabaseResults => "Alt+3",
        }
    }

    /// Returns the platform-native keyboard shortcut label matching the active preset keymap.
    #[must_use]
    pub const fn display_shortcut(self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            match self {
                Self::Project => "⌘1",
                Self::Commit => "⌘9",
                Self::Run => "⌘4",
                Self::Debug => "⌘5",
                Self::Problems => "⌥6",
                Self::Tests => "⌥8",
                Self::Terminal => "⌥F12",
                Self::Structure => "⌘7",
                Self::Database => "⌘6",
                Self::BuildTools => "⌘M",
                Self::DatabaseResults => "⌘3",
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            match self {
                Self::Project => "Alt+1",
                Self::Commit => "Alt+9",
                Self::Run => "Alt+4",
                Self::Debug => "Alt+5",
                Self::Problems => "Alt+Shift+6",
                Self::Tests => "Alt+8",
                Self::Terminal => "Alt+F12",
                Self::Structure => "Alt+7",
                Self::Database => "Alt+6",
                Self::BuildTools => "Alt+M",
                Self::DatabaseResults => "Alt+3",
            }
        }
    }

    /// Returns the tooltip text combining the tool window title and platform shortcut
    /// (for example, `"Project (⌘1)"` on `macOS` or `"Project (Alt+1)"` on `Linux`).
    #[must_use]
    pub fn tooltip_label(self) -> String {
        format!("{} ({})", self.title(), self.display_shortcut())
    }

    /// Returns the dock slot this tool window is anchored to in the Islands layout.
    #[must_use]
    pub const fn side(self) -> DockSide {
        match self {
            Self::Project | Self::Commit | Self::Database => DockSide::Left,
            Self::Structure | Self::BuildTools => DockSide::Right,
            Self::Run
            | Self::Problems
            | Self::Terminal
            | Self::Tests
            | Self::Debug
            | Self::DatabaseResults => DockSide::Bottom,
        }
    }

    /// Stable lowercase identifier persisted in `WorkspaceSession` layout state.
    #[must_use]
    pub const fn session_id(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Commit => "commit",
            Self::Run => "run",
            Self::Problems => "problems",
            Self::Structure => "structure",
            Self::Database => "database",
            Self::BuildTools => "build_tools",
            Self::Terminal => "terminal",
            Self::Tests => "tests",
            Self::Debug => "debug",
            Self::DatabaseResults => "database_results",
        }
    }

    /// Parses a session identifier produced by [`Self::session_id`].
    #[must_use]
    pub fn from_session_id(id: &str) -> Option<Self> {
        match id {
            "project" => Some(Self::Project),
            "commit" | "git" => Some(Self::Commit),
            "run" => Some(Self::Run),
            "problems" => Some(Self::Problems),
            "structure" => Some(Self::Structure),
            "database" => Some(Self::Database),
            "build_tools" => Some(Self::BuildTools),
            "terminal" => Some(Self::Terminal),
            "tests" => Some(Self::Tests),
            "debug" => Some(Self::Debug),
            "database_results" => Some(Self::DatabaseResults),
            _ => None,
        }
    }
}

/// Left-panel mutually exclusive modes exposed on the Project Rail bottom island (`KOVA-096`).
pub const LEFT_STRIPE_TOP_TOOLS: [DockToolId; 3] = [
    DockToolId::Project,
    DockToolId::Commit,
    DockToolId::Database,
];

/// Bottom drawer tool windows (independent from the left panel).
pub const LEFT_STRIPE_BOTTOM_TOOLS: [DockToolId; 6] = [
    DockToolId::Run,
    DockToolId::Debug,
    DockToolId::Problems,
    DockToolId::Tests,
    DockToolId::Terminal,
    DockToolId::DatabaseResults,
];

/// Right tool stripe is removed in `KOVA-096` (no fifth DB column or extra right tool-window).
pub const RIGHT_STRIPE_TOP_TOOLS: [DockToolId; 0] = [];

/// Bottom group of the removed right tool stripe (`KOVA-096`).
pub const RIGHT_STRIPE_BOTTOM_TOOLS: [DockToolId; 0] = [];

/// Dock slot a tool window is anchored to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockSide {
    /// Left dock (next to the 32 px left stripe).
    Left,
    /// Right dock (next to the 30 px right stripe).
    Right,
    /// Bottom panel below the editor area.
    Bottom,
}

/// Identifies which island currently holds keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FocusedRegion {
    /// Left Project dock.
    ProjectDock,
    /// Right Structure dock.
    StructureDock,
    /// Bottom panel (Problems / Run / Terminal).
    BottomPanel,
    /// An editor split pane.
    EditorPane(PaneId),
}

impl FocusedRegion {
    /// Returns a human-readable label for the status bar focus indicator.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProjectDock => "Focus: Project",
            Self::StructureDock => "Focus: Structure",
            Self::BottomPanel => "Focus: Bottom",
            Self::EditorPane(_) => "Focus: Editor",
        }
    }
}

/// Persistent headless state of the dockable Islands workspace.
#[derive(Debug, Clone, PartialEq)]
pub struct DockLayoutState {
    /// Currently open tool in the left dock, if any.
    pub left_open: Option<DockToolId>,
    /// Currently open tool in the right dock, if any.
    pub right_open: Option<DockToolId>,
    /// Currently open tool in the bottom panel, if any.
    pub bottom_open: Option<DockToolId>,
    /// Width of the left dock in logical pixels.
    pub left_width: f32,
    /// Width of the right dock in logical pixels.
    pub right_width: f32,
    /// Height of the bottom panel in logical pixels.
    pub bottom_height: f32,
    /// Currently focused island.
    pub focused: FocusedRegion,
}

impl Default for DockLayoutState {
    fn default() -> Self {
        Self {
            left_open: Some(DockToolId::Project),
            right_open: None,
            bottom_open: None,
            left_width: LEFT_DOCK_DEFAULT_WIDTH_PX,
            right_width: RIGHT_DOCK_DEFAULT_WIDTH_PX,
            bottom_height: BOTTOM_PANEL_DEFAULT_HEIGHT_PX,
            focused: FocusedRegion::EditorPane(PaneId(1)),
        }
    }
}

impl DockLayoutState {
    /// Creates a [`DockLayoutState`] initialized from `UiSettings` dimensions,
    /// clamping to safe UI dock bounds without rejecting valid config values.
    #[must_use]
    pub fn from_ui_settings(sidebar_width: f32, bottom_panel_height: f32) -> Self {
        let mut state = Self::default();
        state.set_left_width(sidebar_width);
        state.set_bottom_height(bottom_panel_height);
        state
    }

    /// Toggles `tool` in the dock slot it belongs to ([`DockToolId::side`]).
    ///
    /// Opening a tool focuses its dock; closing the focused dock returns focus to `editor_pane`.
    /// [`DockToolId::BuildTools`] is hosted in the center editor area (`KOVA-096`) and never
    /// opens a left or right dock column.
    pub fn toggle_tool(&mut self, tool: DockToolId, editor_pane: PaneId) {
        if tool == DockToolId::BuildTools {
            return;
        }
        let was_open = self.is_tool_active(tool);
        match tool.side() {
            DockSide::Left => self.toggle_left(tool),
            DockSide::Right => self.toggle_right(tool),
            DockSide::Bottom => self.toggle_bottom(tool),
        }
        if was_open && self.focused == Self::region_for_side(tool.side()) {
            self.focused = FocusedRegion::EditorPane(editor_pane);
        }
    }

    /// Toggles one of the mutually exclusive left-panel modes (`Files` / `Git` / `Database`).
    ///
    /// Clicking an inactive mode switches to it; clicking the active mode collapses the left
    /// panel and returns focus to `editor_pane`.
    pub fn toggle_left_mode(&mut self, mode: LeftPanelMode, editor_pane: PaneId) {
        self.toggle_tool(mode.tool(), editor_pane);
    }

    /// Returns the currently open [`LeftPanelMode`], if the left panel is open.
    #[must_use]
    pub fn active_left_mode(&self) -> Option<LeftPanelMode> {
        self.left_open.and_then(LeftPanelMode::from_tool)
    }

    /// Returns the focus region that hosts tools anchored to `side`.
    #[must_use]
    pub const fn region_for_side(side: DockSide) -> FocusedRegion {
        match side {
            DockSide::Left => FocusedRegion::ProjectDock,
            DockSide::Right => FocusedRegion::StructureDock,
            DockSide::Bottom => FocusedRegion::BottomPanel,
        }
    }

    /// Toggles a tool in the left dock. Clicking the active tool closes it.
    pub fn toggle_left(&mut self, tool: DockToolId) {
        if self.left_open == Some(tool) {
            self.left_open = None;
        } else {
            self.left_open = Some(tool);
            self.focused = FocusedRegion::ProjectDock;
        }
    }

    /// Toggles a tool in the right dock. Clicking the active tool closes it.
    pub fn toggle_right(&mut self, tool: DockToolId) {
        if self.right_open == Some(tool) {
            self.right_open = None;
        } else {
            self.right_open = Some(tool);
            self.focused = FocusedRegion::StructureDock;
        }
    }

    /// Toggles a tool in the bottom panel. Clicking the active tool closes it.
    pub fn toggle_bottom(&mut self, tool: DockToolId) {
        if self.bottom_open == Some(tool) {
            self.bottom_open = None;
        } else {
            self.bottom_open = Some(tool);
            self.focused = FocusedRegion::BottomPanel;
        }
    }

    /// Sets the left dock width, clamped to `[LEFT_DOCK_MIN_WIDTH_PX, LEFT_DOCK_MAX_WIDTH_PX]`.
    pub fn set_left_width(&mut self, width: f32) {
        if width.is_finite() {
            self.left_width = width.clamp(LEFT_DOCK_MIN_WIDTH_PX, LEFT_DOCK_MAX_WIDTH_PX);
        }
    }

    /// Sets the right dock width, clamped to `[RIGHT_DOCK_MIN_WIDTH_PX, RIGHT_DOCK_MAX_WIDTH_PX]`.
    pub fn set_right_width(&mut self, width: f32) {
        if width.is_finite() {
            self.right_width = width.clamp(RIGHT_DOCK_MIN_WIDTH_PX, RIGHT_DOCK_MAX_WIDTH_PX);
        }
    }

    /// Sets the bottom panel height, clamped to `[BOTTOM_PANEL_MIN_HEIGHT_PX, BOTTOM_PANEL_MAX_HEIGHT_PX]`.
    pub fn set_bottom_height(&mut self, height: f32) {
        if height.is_finite() {
            self.bottom_height =
                height.clamp(BOTTOM_PANEL_MIN_HEIGHT_PX, BOTTOM_PANEL_MAX_HEIGHT_PX);
        }
    }

    /// Returns the rendered height of the bottom drawer: `0.0` when closed, or `bottom_height` when open.
    #[must_use]
    pub const fn effective_bottom_height(&self) -> f32 {
        if self.bottom_open.is_some() {
            self.bottom_height
        } else {
            0.0
        }
    }

    /// Moves keyboard focus to the given region.
    pub fn focus(&mut self, region: FocusedRegion) {
        self.focused = region;
    }

    /// Returns `true` if `tool` is currently open in any dock slot.
    #[must_use]
    pub fn is_tool_active(&self, tool: DockToolId) -> bool {
        self.left_open == Some(tool)
            || self.right_open == Some(tool)
            || self.bottom_open == Some(tool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_layout_opens_project_dock_and_focuses_editor() {
        let state = DockLayoutState::default();
        assert_eq!(state.left_open, Some(DockToolId::Project));
        assert_eq!(state.right_open, None);
        assert_eq!(state.bottom_open, None);
        assert_eq!(state.focused, FocusedRegion::EditorPane(PaneId(1)));
        assert!(state.is_tool_active(DockToolId::Project));
        assert!(!state.is_tool_active(DockToolId::Structure));
    }

    #[test]
    fn toggling_active_tool_closes_it_and_toggling_new_tool_opens_and_focuses() {
        let mut state = DockLayoutState::default();
        state.toggle_left(DockToolId::Project);
        assert_eq!(state.left_open, None);

        state.toggle_right(DockToolId::Structure);
        assert_eq!(state.right_open, Some(DockToolId::Structure));
        assert_eq!(state.focused, FocusedRegion::StructureDock);

        state.toggle_bottom(DockToolId::Problems);
        assert_eq!(state.bottom_open, Some(DockToolId::Problems));
        assert_eq!(state.focused, FocusedRegion::BottomPanel);

        state.toggle_bottom(DockToolId::Terminal);
        assert_eq!(state.bottom_open, Some(DockToolId::Terminal));
    }

    #[test]
    fn toggle_tool_routes_to_anchored_side_and_restores_editor_focus() {
        let mut state = DockLayoutState::default();
        state.toggle_tool(DockToolId::Structure, PaneId(1));
        assert_eq!(state.right_open, Some(DockToolId::Structure));
        assert_eq!(state.focused, FocusedRegion::StructureDock);

        state.toggle_tool(DockToolId::Problems, PaneId(1));
        assert_eq!(state.bottom_open, Some(DockToolId::Problems));
        state.toggle_tool(DockToolId::Run, PaneId(1));
        assert_eq!(state.bottom_open, Some(DockToolId::Run));

        state.toggle_tool(DockToolId::Run, PaneId(7));
        assert_eq!(state.bottom_open, None);
        assert_eq!(state.focused, FocusedRegion::EditorPane(PaneId(7)));

        state.toggle_tool(DockToolId::Commit, PaneId(1));
        assert_eq!(state.left_open, Some(DockToolId::Commit));
        assert!(!state.is_tool_active(DockToolId::Project));
        assert_eq!(DockToolId::Terminal.side(), DockSide::Bottom);
        assert_eq!(DockToolId::Tests.side(), DockSide::Bottom);
        assert_eq!(DockToolId::Structure.shortcut(), "Alt+7");
    }

    #[test]
    fn dimensions_are_clamped_and_ignore_non_finite_values() {
        let mut state = DockLayoutState::from_ui_settings(50.0, 999.0);
        assert!((state.left_width - LEFT_DOCK_MIN_WIDTH_PX).abs() < f32::EPSILON);
        assert!((state.bottom_height - BOTTOM_PANEL_MAX_HEIGHT_PX).abs() < f32::EPSILON);

        state.set_left_width(f32::NAN);
        assert!((state.left_width - LEFT_DOCK_MIN_WIDTH_PX).abs() < f32::EPSILON);

        state.set_right_width(700.0);
        assert!((state.right_width - RIGHT_DOCK_MAX_WIDTH_PX).abs() < f32::EPSILON);
    }

    #[test]
    fn display_shortcut_and_tooltip_label_cover_all_tools_on_current_platform() {
        let expected: [(DockToolId, &str, &str); 11] = if cfg!(target_os = "macos") {
            [
                (DockToolId::Project, "⌘1", "Project (⌘1)"),
                (DockToolId::Commit, "⌘9", "Commit (⌘9)"),
                (DockToolId::Run, "⌘4", "Run (⌘4)"),
                (DockToolId::Debug, "⌘5", "Debug (⌘5)"),
                (DockToolId::Problems, "⌥6", "Problems (⌥6)"),
                (DockToolId::Tests, "⌥8", "Tests (⌥8)"),
                (DockToolId::Terminal, "⌥F12", "Terminal (⌥F12)"),
                (DockToolId::Structure, "⌘7", "Structure (⌘7)"),
                (DockToolId::Database, "⌘6", "Database (⌘6)"),
                (DockToolId::BuildTools, "⌘M", "Maven / Gradle (⌘M)"),
                (DockToolId::DatabaseResults, "⌘3", "Database Results (⌘3)"),
            ]
        } else {
            [
                (DockToolId::Project, "Alt+1", "Project (Alt+1)"),
                (DockToolId::Commit, "Alt+9", "Commit (Alt+9)"),
                (DockToolId::Run, "Alt+4", "Run (Alt+4)"),
                (DockToolId::Debug, "Alt+5", "Debug (Alt+5)"),
                (
                    DockToolId::Problems,
                    "Alt+Shift+6",
                    "Problems (Alt+Shift+6)",
                ),
                (DockToolId::Tests, "Alt+8", "Tests (Alt+8)"),
                (DockToolId::Terminal, "Alt+F12", "Terminal (Alt+F12)"),
                (DockToolId::Structure, "Alt+7", "Structure (Alt+7)"),
                (DockToolId::Database, "Alt+6", "Database (Alt+6)"),
                (DockToolId::BuildTools, "Alt+M", "Maven / Gradle (Alt+M)"),
                (
                    DockToolId::DatabaseResults,
                    "Alt+3",
                    "Database Results (Alt+3)",
                ),
            ]
        };

        assert_eq!(expected.len(), DockToolId::ALL.len());
        for (tool, shortcut, tooltip) in expected {
            assert_eq!(tool.display_shortcut(), shortcut);
            assert_eq!(tool.tooltip_label(), tooltip);
        }
    }

    #[test]
    fn stripe_tool_lists_expose_left_modes_without_right_column_duplicates() {
        let mut seen = Vec::new();
        for group in [
            LEFT_STRIPE_TOP_TOOLS.as_slice(),
            LEFT_STRIPE_BOTTOM_TOOLS.as_slice(),
            RIGHT_STRIPE_TOP_TOOLS.as_slice(),
            RIGHT_STRIPE_BOTTOM_TOOLS.as_slice(),
        ] {
            for &tool in group {
                assert!(
                    !seen.contains(&tool),
                    "duplicate tool {tool:?} in stripe lists"
                );
                seen.push(tool);
            }
        }

        assert_eq!(
            LEFT_STRIPE_TOP_TOOLS,
            [
                DockToolId::Project,
                DockToolId::Commit,
                DockToolId::Database
            ]
        );
        assert!(LEFT_STRIPE_BOTTOM_TOOLS.contains(&DockToolId::Run));
        assert!(LEFT_STRIPE_BOTTOM_TOOLS.contains(&DockToolId::Debug));
        assert_eq!(RIGHT_STRIPE_TOP_TOOLS.as_slice(), []);
        assert_eq!(RIGHT_STRIPE_BOTTOM_TOOLS.as_slice(), []);
        assert_eq!(DockToolId::Database.side(), DockSide::Left);
    }

    #[test]
    fn toggling_debug_tool_activates_bottom_panel_and_stripe_state() {
        let mut state = DockLayoutState::default();
        assert!(!state.is_tool_active(DockToolId::Debug));

        state.toggle_tool(DockToolId::Debug, PaneId(1));
        assert_eq!(state.bottom_open, Some(DockToolId::Debug));
        assert_eq!(state.focused, FocusedRegion::BottomPanel);
        assert!(state.is_tool_active(DockToolId::Debug));

        state.toggle_tool(DockToolId::Debug, PaneId(1));
        assert_eq!(state.bottom_open, None);
        assert!(!state.is_tool_active(DockToolId::Debug));
    }

    #[test]
    fn session_id_roundtrips_every_dock_tool() {
        for tool in DockToolId::ALL {
            assert_eq!(DockToolId::from_session_id(tool.session_id()), Some(tool));
        }
        assert_eq!(DockToolId::from_session_id("git"), Some(DockToolId::Commit));
        assert_eq!(DockToolId::from_session_id("unknown"), None);
    }

    #[test]
    fn bottom_drawer_starts_at_zero_opens_to_210_resizes_and_preserves_left_drawer() {
        let mut state = DockLayoutState::default();
        assert_eq!(state.bottom_open, None);
        assert!((state.effective_bottom_height() - 0.0).abs() < f32::EPSILON);
        assert!((state.bottom_height - 210.0).abs() < f32::EPSILON);
        let initial_left = state.left_open;

        // ⌘4 Run opens bottom drawer to 210px without changing left_open.
        state.toggle_tool(DockToolId::Run, PaneId(1));
        assert_eq!(state.bottom_open, Some(DockToolId::Run));
        assert!((state.effective_bottom_height() - 210.0).abs() < f32::EPSILON);
        assert_eq!(state.left_open, initial_left);

        // Resizing updates effective_bottom_height within bounds.
        state.set_bottom_height(315.0);
        assert!((state.effective_bottom_height() - 315.0).abs() < f32::EPSILON);

        // ⌘5 Debug switches bottom drawer to Debug without altering left_open.
        state.toggle_tool(DockToolId::Debug, PaneId(1));
        assert_eq!(state.bottom_open, Some(DockToolId::Debug));
        assert!((state.effective_bottom_height() - 315.0).abs() < f32::EPSILON);
        assert_eq!(state.left_open, initial_left);

        // Closing bottom drawer returns effective height to 0px and still preserves left_open.
        state.toggle_tool(DockToolId::Debug, PaneId(1));
        assert_eq!(state.bottom_open, None);
        assert!((state.effective_bottom_height() - 0.0).abs() < f32::EPSILON);
        assert_eq!(state.left_open, initial_left);
    }
}
