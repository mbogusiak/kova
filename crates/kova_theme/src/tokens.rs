//! Semantic token groups for Aether UI surfaces, typography, borders, editor, gutter, and terminal.

use serde::{Deserialize, Serialize};

use crate::{color::RgbaColor, plugin::PluginVariants, syntax::SyntaxTokens};

/// Required thickness of the stable worktree identity line in logical pixels.
pub const WORKTREE_ID_LINE_WIDTH_PX: u8 = 2;

/// Complete set of semantic token sections defining an Aether theme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticTokens {
    /// Islands UI elevated surfaces and interaction states (`[surfaces]`).
    pub surfaces: SurfaceTokens,
    /// UI text hierarchy, including accessible informational labels (`[text]`).
    pub text: UiTextTokens,
    /// Structural borders, dividers, focus rings, and accessible control outlines (`[borders]`).
    pub borders: BorderTokens,
    /// Text editor canvas, selections, inlay hints, and diagnostics (`[editor]`).
    pub editor: EditorTokens,
    /// Editor gutter line numbers, run icons, breakpoints, and Git diff bars (`[gutter]`).
    pub gutter: GutterTokens,
    /// Tree-sitter syntax highlight tokens (`[syntax]`).
    pub syntax: SyntaxTokens,
    /// Integrated PTY terminal ANSI 16 palette (`[terminal]`).
    pub terminal: TerminalPalette,
    /// WASM plugin declarative UI component variants (`[plugins]`).
    pub plugins: PluginVariants,
    /// State colors with fixed meanings shared by all themes (`[status]`).
    #[serde(default)]
    pub status: StatusTokens,
    /// Stable, non-alarming worktree identity colors (`[worktree]`).
    #[serde(default)]
    pub worktree: WorktreeTokens,
}

/// Fixed semantic state colors (`[status]`); values are stable across themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusTokens {
    /// Blocked task or STAGING environment (`#E5A00D`).
    pub blocked_staging: RgbaColor,
    /// Errors, breakpoints, destructive actions, or PROD (`#E05252`).
    pub error_breakpoint_destruction_prod: RgbaColor,
    /// Ready, running, connected, or add action (`#3FB950`).
    pub ready_running_connected_add: RgbaColor,
    /// Working, modified, or active tool (`#3B82F6`).
    pub working_modified_active_tool: RgbaColor,
}

/// Named UI states governed by the fixed status color semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusState {
    /// A blocked task.
    Blocked,
    /// A staging environment.
    Staging,
    /// An error.
    Error,
    /// A breakpoint.
    Breakpoint,
    /// A destructive action.
    Destructive,
    /// A production environment.
    Production,
    /// A ready task.
    Ready,
    /// A running process.
    Running,
    /// A connected service.
    Connected,
    /// An add action.
    Add,
    /// Work in progress.
    Working,
    /// Modified content.
    Modified,
    /// The active tool.
    ActiveTool,
}

impl Default for StatusTokens {
    fn default() -> Self {
        Self {
            blocked_staging: RgbaColor::rgb(0xE5, 0xA0, 0x0D),
            error_breakpoint_destruction_prod: RgbaColor::rgb(0xE0, 0x52, 0x52),
            ready_running_connected_add: RgbaColor::rgb(0x3F, 0xB9, 0x50),
            working_modified_active_tool: RgbaColor::rgb(0x3B, 0x82, 0xF6),
        }
    }
}

impl StatusTokens {
    /// Resolves every named state to its product-defined semantic color.
    #[must_use]
    pub const fn color_for(self, state: StatusState) -> RgbaColor {
        match state {
            StatusState::Blocked | StatusState::Staging => self.blocked_staging,
            StatusState::Error
            | StatusState::Breakpoint
            | StatusState::Destructive
            | StatusState::Production => self.error_breakpoint_destruction_prod,
            StatusState::Ready
            | StatusState::Running
            | StatusState::Connected
            | StatusState::Add => self.ready_running_connected_add,
            StatusState::Working | StatusState::Modified | StatusState::ActiveTool => {
                self.working_modified_active_tool
            }
        }
    }
}

/// Stable cool line colors identifying worktrees (`[worktree]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeTokens {
    /// Main worktree line (`#64748B`).
    pub main: RgbaColor,
    /// First worktree line (`#6366F1`).
    pub wt1: RgbaColor,
    /// Second worktree line (`#14B8A6`).
    pub wt2: RgbaColor,
    /// Third worktree line (`#8B5CF6`).
    pub wt3: RgbaColor,
    /// Fourth worktree line (`#0EA5E9`).
    pub wt4: RgbaColor,
}

impl Default for WorktreeTokens {
    fn default() -> Self {
        Self {
            main: RgbaColor::rgb(0x64, 0x74, 0x8B),
            wt1: RgbaColor::rgb(0x63, 0x66, 0xF1),
            wt2: RgbaColor::rgb(0x14, 0xB8, 0xA6),
            wt3: RgbaColor::rgb(0x8B, 0x5C, 0xF6),
            wt4: RgbaColor::rgb(0x0E, 0xA5, 0xE9),
        }
    }
}

/// A named worktree identity slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeSlot {
    /// The main worktree.
    Main,
    /// The first auxiliary worktree.
    Wt1,
    /// The second auxiliary worktree.
    Wt2,
    /// The third auxiliary worktree.
    Wt3,
    /// The fourth auxiliary worktree.
    Wt4,
}

/// Rendering data for a worktree identity indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorktreeIndicator {
    /// Stable cool color for the selected slot.
    pub color: RgbaColor,
    /// Indicator thickness in logical pixels.
    pub width_px: u8,
}

impl WorktreeTokens {
    /// Resolves a worktree slot to its stable cool color and 2px indicator width.
    #[must_use]
    pub const fn indicator(self, slot: WorktreeSlot) -> WorktreeIndicator {
        let color = match slot {
            WorktreeSlot::Main => self.main,
            WorktreeSlot::Wt1 => self.wt1,
            WorktreeSlot::Wt2 => self.wt2,
            WorktreeSlot::Wt3 => self.wt3,
            WorktreeSlot::Wt4 => self.wt4,
        };
        WorktreeIndicator {
            color,
            width_px: WORKTREE_ID_LINE_WIDTH_PX,
        }
    }
}

/// Islands UI surface hierarchy and interaction backdrop tokens (`[surfaces]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceTokens {
    /// Outer window and dock surface (`#111215` in the dark preset).
    pub canvas: RgbaColor,
    /// Docked tool window islands (`Project`, `Structure`, `JUnit`, `Terminal`).
    pub island: RgbaColor,
    /// Active code editor island.
    pub editor: RgbaColor,
    /// Floating popups, `Search Everywhere`, completions, and tooltips.
    pub elevated: RgbaColor,
    /// Translucent scrim behind modal overlays.
    pub overlay: RgbaColor,
    /// Hover surface for list rows, tree items, and buttons.
    pub hover: RgbaColor,
    /// Selected row or active item surface.
    pub active: RgbaColor,
    /// Inactive document tab background.
    pub tab_inactive: RgbaColor,
    /// Active document tab background.
    pub tab_active: RgbaColor,
    /// Bottom status bar surface.
    pub statusbar: RgbaColor,
    /// Recessed input surface (`#16171A` in the dark preset).
    pub input: RgbaColor,
    /// Resting overlay scrollbar thumb color.
    pub scrollbar_thumb: RgbaColor,
    /// Hovered or dragged scrollbar thumb color.
    pub scrollbar_thumb_hover: RgbaColor,
}

/// UI typography color tokens (`[text]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiTextTokens {
    /// Primary labels, file names, active tabs, and headings.
    pub primary: RgbaColor,
    /// Secondary labels, package paths, and status metadata.
    pub secondary: RgbaColor,
    /// Placeholders, disabled labels, and shortcut hints.
    pub muted: RgbaColor,
    /// Accessible informational text for essential secondary labels.
    #[serde(default = "default_informational_text")]
    pub informational: RgbaColor,
    /// Foreground text placed on primary/focus accent fills.
    pub inverse: RgbaColor,
}

fn default_informational_text() -> RgbaColor {
    RgbaColor::rgb(0x9D, 0xA0, 0xA8)
}

/// Structural borders, dividers, focus rings, and accessible control outlines (`[borders]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BorderTokens {
    /// Outer `1px` border around each Islands UI container.
    pub island: RgbaColor,
    /// Subtle internal dividers between tab bars, headers, and sections.
    pub subtle: RgbaColor,
    /// Stronger borders for elevated popups and secondary controls.
    pub strong: RgbaColor,
    /// Keyboard focus ring outline (`Omarchy` keyboard-first navigation).
    pub focus: RgbaColor,
    /// Active tab indicator bar.
    pub tab_indicator: RgbaColor,
    /// Resting border for text inputs and select boxes.
    pub input: RgbaColor,
    /// Accessible outline for controls on their recessed input surface.
    #[serde(default = "default_accessible_control_border")]
    pub accessible_control: RgbaColor,
}

fn default_accessible_control_border() -> RgbaColor {
    RgbaColor::rgb(0x6F, 0x73, 0x7A)
}

/// Code editor viewport, selection, inlay hint, and diagnostic tokens (`[editor]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditorTokens {
    /// Main text area background.
    pub background: RgbaColor,
    /// Default code foreground color.
    pub foreground: RgbaColor,
    /// Current cursor line background highlight.
    pub line_highlight: RgbaColor,
    /// Active selection background.
    pub selection: RgbaColor,
    /// Inactive split selection background.
    pub selection_inactive: RgbaColor,
    /// Text cursor / Vim block color.
    pub cursor: RgbaColor,
    /// Vertical indentation guides.
    pub indent_guide: RgbaColor,
    /// Active scope indentation guide.
    pub indent_guide_active: RgbaColor,
    /// Visible whitespace glyphs.
    pub whitespace: RgbaColor,
    /// Matching bracket background highlight.
    pub bracket_match_bg: RgbaColor,
    /// Matching bracket border outline.
    pub bracket_match_border: RgbaColor,
    /// Non-active search match highlight.
    pub find_match: RgbaColor,
    /// Current search match highlight.
    pub find_match_current: RgbaColor,
    /// Inline inlay hint pill background.
    pub inlay_hint_bg: RgbaColor,
    /// Inline inlay hint text color.
    pub inlay_hint_fg: RgbaColor,
    /// Compiler / LSP error underline color.
    pub diagnostic_error: RgbaColor,
    /// Compiler / LSP warning underline color.
    pub diagnostic_warning: RgbaColor,
    /// Compiler / LSP info underline color.
    pub diagnostic_info: RgbaColor,
    /// Compiler / LSP hint underline color.
    pub diagnostic_hint: RgbaColor,
}

/// Editor gutter tokens (`[gutter]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GutterTokens {
    /// Gutter background color.
    pub background: RgbaColor,
    /// Inactive line numbers.
    pub line_number: RgbaColor,
    /// Line numbers on rows containing active cursors.
    pub line_number_active: RgbaColor,
    /// Code folding chevron icons.
    pub fold_marker: RgbaColor,
    /// Runnable `main` / `@Test` play icon (`▶`).
    pub run_icon: RgbaColor,
    /// Debug launch icon.
    pub debug_icon: RgbaColor,
    /// Active JVM debugger breakpoint dot.
    pub breakpoint: RgbaColor,
    /// Git added lines bar.
    pub git_added: RgbaColor,
    /// Git modified lines bar.
    pub git_modified: RgbaColor,
    /// Git deleted lines marker.
    pub git_deleted: RgbaColor,
}

/// Terminal background, cursor, selection, and ANSI 16 palette (`[terminal]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalPalette {
    /// Terminal viewport background.
    pub background: RgbaColor,
    /// Default terminal text foreground.
    pub foreground: RgbaColor,
    /// Terminal cursor color.
    pub cursor: RgbaColor,
    /// Text color inside a solid terminal cursor block.
    pub cursor_text: RgbaColor,
    /// Terminal text selection background.
    pub selection_bg: RgbaColor,
    /// Terminal text selection foreground.
    pub selection_fg: RgbaColor,
    /// ANSI color 0 (`black`).
    pub black: RgbaColor,
    /// ANSI color 1 (`red`).
    pub red: RgbaColor,
    /// ANSI color 2 (`green`).
    pub green: RgbaColor,
    /// ANSI color 3 (`yellow`).
    pub yellow: RgbaColor,
    /// ANSI color 4 (`blue`).
    pub blue: RgbaColor,
    /// ANSI color 5 (`magenta`).
    pub magenta: RgbaColor,
    /// ANSI color 6 (`cyan`).
    pub cyan: RgbaColor,
    /// ANSI color 7 (`white`).
    pub white: RgbaColor,
    /// ANSI color 8 (`bright_black`).
    pub bright_black: RgbaColor,
    /// ANSI color 9 (`bright_red`).
    pub bright_red: RgbaColor,
    /// ANSI color 10 (`bright_green`).
    pub bright_green: RgbaColor,
    /// ANSI color 11 (`bright_yellow`).
    pub bright_yellow: RgbaColor,
    /// ANSI color 12 (`bright_blue`).
    pub bright_blue: RgbaColor,
    /// ANSI color 13 (`bright_magenta`).
    pub bright_magenta: RgbaColor,
    /// ANSI color 14 (`bright_cyan`).
    pub bright_cyan: RgbaColor,
    /// ANSI color 15 (`bright_white`).
    pub bright_white: RgbaColor,
}

impl TerminalPalette {
    /// Looks up one of the 16 standard ANSI colors by index (`0..=15`).
    #[must_use]
    pub const fn ansi(&self, index: u8) -> Option<RgbaColor> {
        match index {
            0 => Some(self.black),
            1 => Some(self.red),
            2 => Some(self.green),
            3 => Some(self.yellow),
            4 => Some(self.blue),
            5 => Some(self.magenta),
            6 => Some(self.cyan),
            7 => Some(self.white),
            8 => Some(self.bright_black),
            9 => Some(self.bright_red),
            10 => Some(self.bright_green),
            11 => Some(self.bright_yellow),
            12 => Some(self.bright_blue),
            13 => Some(self.bright_magenta),
            14 => Some(self.bright_cyan),
            15 => Some(self.bright_white),
            _ => None,
        }
    }
}
