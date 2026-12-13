//! Virtualized 120 FPS code editor view (`EditorView`) with cursors, selections,
//! keyboard, IME, mouse and clipboard input (`< 5 ms` dispatch).

pub mod actions;
pub mod completion;
pub mod element;
pub mod find;
pub mod folding;
pub mod highlight;
pub mod hover_doc;
pub mod ime;
pub mod input;
pub mod jsx;
pub mod line_cache;
pub mod parameter_info;
pub mod quick_fix;
pub mod refactor;
pub mod shared;
pub mod state;
pub mod syntax;
pub mod viewport;
pub mod vim;

use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, ClipboardItem, Context, EventEmitter, FocusHandle, Font, FontFallbacks,
    FontFeatures, FontStyle, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point,
    Render, ScrollWheelEvent, ShapedLine, SharedString, Styled as _, Task, Window, div, px,
};
use kova_buffer::{Buffer, BufferSnapshot, BufferVersion, Motion, SelectionSet, TextEdit};
use kova_core::completion::CompletionTextEdit;
use kova_core::diagnostics::EditorDiagnostic as HighlightDiagnostic;
use kova_core::navigation::{SourceLanguageKind, navigable_identifier_at_byte};
use kova_core::quick_fix::compose_quick_fix_edits;
use kova_syntax::EntryPoint;
use kova_tools::git::{GitRepository, gutter_hunks};
use smallvec::SmallVec;

use crate::dock::ProblemSeverity;
use crate::editor::completion::{CaretWindowRect, CompletionInsertion};

use crate::editor::element::EditorCanvasElement;
use crate::editor::find::{FindBarField, FindBarState, FindKeyOutcome, render_find_bar};
use crate::editor::folding::{FoldMap, VisualLineMapping};
use crate::editor::input::{EditorKeyCommand, InputLatencyStats, KeyMods, map_editor_key};
pub use crate::editor::jsx::{
    JsxTagPair, jsx_auto_close_tag, jsx_find_matching_tag_range, supports_jsx_tags,
};
use crate::editor::line_cache::ShapedLineCache;
pub use crate::editor::shared::SharedBuffer;
use crate::editor::state::EditorState;
use crate::editor::syntax::EditorSyntax;
use crate::editor::viewport::{
    DEFAULT_EDITOR_FONT_SIZE_PX, GutterSlot, SCROLLBAR_RIGHT_MARGIN_PX, ViewportMetrics,
};
use crate::editor::vim::{CursorRenderKind, VimBridge, VimKeyResult};
use crate::git::EditorGitState;

const SCROLL_LINES_MULTIPLIER: f32 = 3.0;
const SCROLLBAR_HIT_WIDTH_PX: f32 = 12.0;
/// Caret blink half-period (`editor_ux_guidelines.md` §4).
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);
/// Drag auto-scroll tick (~120 Hz).
const AUTOSCROLL_TICK: Duration = Duration::from_millis(8);
/// Upper bound for drag auto-scroll speed, in lines per tick.
const AUTOSCROLL_MAX_LINES_PER_TICK: f32 = 4.0;
/// Text inserted by `Tab` in Phase 0 (4 spaces; configurable indentation lands in Phase 1).
const TAB_INSERT: &str = "    ";

/// Built-in Phase 0 welcome buffer displayed before CLI file loading (`KOVA-016`).
const WELCOME_DEMO_TEXT: &str = "\
// Kova IDE — Phase 0 Virtualized Editor (120 FPS)
// Backed by O(1) BufferSnapshot (ropey::Rope) & Kova Islands Dark

package dev.kova.demo;

import java.util.List;

public final class KovaApplication {
    private static final String ENGINE = \"GPUI 120 FPS\";

    public static void main(String[] args) {
        var features = List.of(
            \"O(1) Rope snapshots\",
            \"Virtualized viewport + gutter\",
            \"Zero full-file UI allocations\"
        );
        features.forEach(System.out::println);
    }
}
";

#[derive(Debug, Clone, Copy)]
struct ScrollbarDrag {
    start_mouse_y: f32,
    start_scroll_y: f32,
}

/// Active left-button drag selection mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    /// No selection drag in progress.
    None,
    /// Character-wise drag started in the text area.
    Text,
    /// Whole-line drag started in the gutter, anchored at `anchor_row`.
    Lines { anchor_row: usize },
}

/// A visible line cached from the last prepaint.
#[derive(Debug, Clone)]
pub(crate) struct VisibleShapedLine {
    /// 0-based buffer line.
    pub(crate) row: usize,
    /// 0-based visual row (after folding).
    pub(crate) visual_row: usize,
    /// Shaped text of the visible byte window.
    pub(crate) shaped: ShapedLine,
    /// Line-local start byte of the shaped window.
    pub(crate) byte_start: usize,
    /// Horizontal pixel offset of the shaped window inside the line.
    pub(crate) x_offset: f32,
}

/// Whether an [`EditorView`] belongs to the active split pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaneRole {
    Active,
    Inactive,
}

/// Events emitted by [`EditorView`] to its owner (the workspace shell).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorEvent {
    /// The shared document was edited through this view.
    Edited,
    /// The primary caret moved (`KOVA-077`).
    CursorMoved,
    /// The editor viewport was scrolled by wheel or scrollbar drag (`KOVA-077`).
    Scrolled,
    /// The view was clicked and took keyboard focus.
    Focused,
    /// A gutter `▶` icon (or `Ctrl+Shift+R` on its line) asked to run an entry point.
    RunEntryPoint(Box<EntryPoint>),
    /// A click on the line numbers asked to toggle a breakpoint on buffer row `usize`
    /// (`KOVA-041`).
    ToggleBreakpoint(usize),
    /// `Cmd+Click` (macOS) / `Ctrl+Click` (Linux) on a navigable identifier (`KOVA-051`).
    GoToDefinition {
        /// 0-based buffer row.
        row: usize,
        /// Byte offset of the clicked identifier.
        byte: usize,
    },
    /// User typed `.`, `:` or one identifier character in editable text mode; shell may trigger
    /// completion (`KOVA-052`, as-you-type `KOVA-074`).
    CompletionAutoTrigger {
        /// Typed trigger character (`'.'` or `':'`).
        ch: char,
        /// Primary caret byte offset immediately after the character was inserted.
        cursor_byte: usize,
    },
    /// Right-click in the editor surface or gutter (`KOVA-063`).
    ContextMenuRequested {
        /// Window-space cursor position where the popup should anchor.
        position: Point<Pixels>,
        /// 0-based buffer row under the cursor.
        row: usize,
        /// Clamped UTF-8 byte offset under the cursor.
        byte: usize,
        /// Whether the click landed in the gutter rather than the code area.
        in_gutter: bool,
    },
    /// Pointer lingered `~300 ms` over a navigable identifier without `Cmd`/`Ctrl` held (`KOVA-075`).
    HoverDocRequested {
        /// Hovered UTF-8 byte offset.
        byte: usize,
        /// Byte range of the hovered identifier.
        ident_range: Range<usize>,
    },
    /// Pointer moved off the previously hovered identifier or outside the editor canvas (`KOVA-075`).
    HoverPointerLeft,
    /// Editor scrolled or received a pointer press that should dismiss any open Quick Doc card (`KOVA-075`).
    HoverDismissRequested,
    /// User clicked a red lightbulb in the gutter to trigger Quick Fix (`KOVA-081`).
    QuickFixRequested {
        /// 0-based buffer row of the clicked lightbulb.
        row: usize,
        /// Byte offset of the diagnostic/symbol on that row.
        byte: usize,
    },
}

/// Inline diagnostic range and gutter Quick Fix indicator (`KOVA-081`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDiagnostic {
    /// 0-based buffer row.
    pub row: usize,
    /// UTF-8 byte range to underline with a squiggle.
    pub byte_range: Range<usize>,
    /// Diagnostic severity (`Error` → red squiggle + red lightbulb).
    pub severity: ProblemSeverity,
    /// Diagnostic message.
    pub message: String,
    /// Whether a red Quick Fix lightbulb should appear in the gutter for `row`.
    pub has_quick_fix: bool,
    /// Whether the overlay painter draws a squiggle (`false` when the text runs already carry the
    /// wavy underline, `KOVA-076`).
    pub squiggle: bool,
}

/// Identifier currently underlined under `Cmd+Hover` / `Ctrl+Hover` (`KOVA-051`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HoveredLink {
    pub(crate) row: usize,
    pub(crate) byte_range: Range<usize>,
}

/// Hover state for `Cmd+Hover` / `Ctrl+Hover` link underlining (`KOVA-051`).
#[derive(Debug, Default)]
struct HoverLinkState {
    modifier_held: bool,
    last_position: Option<Point<Pixels>>,
    link: Option<HoveredLink>,
}

/// Returns `true` when the mouse/modifier state matches the platform's *Go to Definition*
/// activator (`Cmd` on macOS, `Ctrl` on Linux/others) with no `Alt` (multi-cursor) or `Shift`.
#[must_use]
pub const fn is_go_to_def_modifiers(modifiers: gpui::Modifiers, macos: bool) -> bool {
    if modifiers.alt || modifiers.shift {
        return false;
    }
    if macos {
        modifiers.platform && !modifiers.control
    } else {
        modifiers.control && !modifiers.platform
    }
}

/// Debugger decorations of the gutter (`KOVA-041`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DebugGutter {
    /// Breakpoint icons by 0-based buffer row.
    pub breakpoints: std::collections::BTreeMap<usize, crate::debugger::BreakpointIcon>,
    /// 0-based buffer row of the current execution point.
    pub execution_row: Option<usize>,
}

/// Virtualized GPUI code editor view operating strictly on $O(1)$ [`BufferSnapshot`]s.
#[derive(Debug)]
pub struct EditorView {
    state: EditorState,
    pane_role: PaneRole,
    last_emitted_version: BufferVersion,
    last_emitted_head: usize,
    scroll_offset: Point<f32>,
    max_scroll_x: f32,
    last_viewport: ViewportMetrics,
    last_gutter_width_px: f32,
    last_canvas_bounds: Bounds<Pixels>,
    visible_shaped_lines: Vec<VisibleShapedLine>,
    font_size_px: f32,
    font_family: SharedString,
    resolved_font_family: Option<SharedString>,
    line_cache: ShapedLineCache<ShapedLine>,
    line_scratch: String,
    scrollbar_hovered: bool,
    scrollbar_drag: Option<ScrollbarDrag>,
    drag_mode: DragMode,
    last_drag_position: Option<Point<Pixels>>,
    autoscroll_running: bool,
    /// Modal Vim bridge while Vim mode is enabled (`KOVA-026`).
    vim: Option<VimBridge>,
    cursor_visible: bool,
    blink_epoch: u64,
    input_latency: InputLatencyStats,
    focus_handle: FocusHandle,
    syntax: Option<Arc<EditorSyntax>>,
    syntax_revision: u64,
    sql_entry_points: Vec<EntryPoint>,
    fold_map: FoldMap,
    fold_pills: Vec<(Bounds<Pixels>, usize)>,
    debug_gutter: DebugGutter,
    git: EditorGitState,
    git_base_task: Option<Task<()>>,
    git_diff_task: Option<Task<()>>,
    language_hint: SourceLanguageKind,
    hover_link: HoverLinkState,
    hover_doc_epoch: u64,
    hover_doc_ident: Option<Range<usize>>,
    find_bar: FindBarState,
    find_focus_handle: FocusHandle,
    diagnostics: Vec<EditorDiagnostic>,
}

impl EditorView {
    /// Creates a new [`EditorView`] backed by `buffer`.
    #[must_use]
    pub fn new(buffer: Buffer, cx: &mut Context<'_, Self>) -> Self {
        Self::with_shared_buffer(SharedBuffer::new(buffer), cx)
    }

    /// Creates an [`EditorView`] over an existing [`SharedBuffer`] (the same file in another
    /// split). The new view has its own caret at the top and an independent scroll offset.
    #[must_use]
    pub fn with_shared_buffer(buffer: SharedBuffer, cx: &mut Context<'_, Self>) -> Self {
        let line_height = ViewportMetrics::quantized_line_height(DEFAULT_EDITOR_FONT_SIZE_PX);
        let last_emitted_version = buffer.version();
        let state = EditorState::with_shared_buffer(buffer);
        let initial_head = state.primary_head();
        Self {
            last_emitted_version,
            last_emitted_head: initial_head,
            state,
            pane_role: PaneRole::Active,
            scroll_offset: Point::new(0.0, 0.0),
            max_scroll_x: 0.0,
            last_viewport: ViewportMetrics::new(line_height, 7.8, 800.0, 600.0),
            last_gutter_width_px: 92.0,
            last_canvas_bounds: Bounds::default(),
            visible_shaped_lines: Vec::new(),
            font_size_px: DEFAULT_EDITOR_FONT_SIZE_PX,
            font_family: SharedString::from("JetBrains Mono"),
            resolved_font_family: None,
            line_cache: ShapedLineCache::default(),
            line_scratch: String::with_capacity(256),
            scrollbar_hovered: false,
            scrollbar_drag: None,
            drag_mode: DragMode::None,
            last_drag_position: None,
            autoscroll_running: false,
            vim: None,
            cursor_visible: true,
            blink_epoch: 0,
            input_latency: InputLatencyStats::default(),
            focus_handle: cx.focus_handle(),
            syntax: None,
            syntax_revision: 0,
            sql_entry_points: Vec::new(),
            fold_map: FoldMap::new(),
            fold_pills: Vec::new(),
            debug_gutter: DebugGutter::default(),
            git: EditorGitState::default(),
            git_base_task: None,
            git_diff_task: None,
            language_hint: SourceLanguageKind::Unknown,
            hover_link: HoverLinkState::default(),
            hover_doc_epoch: 0,
            hover_doc_ident: None,
            find_bar: FindBarState::new(),
            find_focus_handle: cx.focus_handle(),
            diagnostics: Vec::new(),
        }
    }

    /// Sets the source language hint used for `Cmd+Hover` / `Cmd+Click` identifier checks.
    pub fn set_language_hint(&mut self, language: SourceLanguageKind) {
        if self.language_hint != language {
            self.language_hint = language;
            self.refresh_sql_entry_points();
        }
    }

    /// Returns the source language hint of this editor view.
    #[must_use]
    pub const fn language_hint(&self) -> SourceLanguageKind {
        self.language_hint
    }

    /// Enables or disables JSX/HTML auto-closing and linked open/close tag rename (`KOVA-130`).
    pub const fn set_jsx_tags_enabled(&mut self, enabled: bool) {
        self.state.set_jsx_tags_enabled(enabled);
    }

    /// Returns `true` when JSX/HTML tag helpers are enabled for this view.
    #[must_use]
    pub const fn jsx_tags_enabled(&self) -> bool {
        self.state.jsx_tags_enabled()
    }

    /// Returns `true` when this buffer is read-only (e.g. a decompiled class).
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        self.state.is_read_only()
    }

    /// Enables or disables read-only mode on this view.
    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<'_, Self>) {
        if self.state.is_read_only() == read_only {
            return;
        }
        self.state.set_read_only(read_only);
        if read_only {
            self.force_vim_normal(cx);
        }
        cx.notify();
    }

    pub(crate) const fn hovered_link(&self) -> Option<&HoveredLink> {
        self.hover_link.link.as_ref()
    }

    /// Updates whether the `Cmd`/`Ctrl` Go-to-Definition modifier is held and refreshes the
    /// underlined identifier immediately without requiring mouse movement.
    pub fn set_go_to_def_modifier_held(&mut self, held: bool, cx: &mut Context<'_, Self>) {
        self.hover_link.modifier_held = held;
        if held {
            self.cancel_hover_doc_timer();
        }
        if self.recompute_hovered_link() {
            cx.notify();
        }
    }

    fn cancel_hover_doc_timer(&mut self) {
        self.hover_doc_ident = None;
        self.hover_doc_epoch = self.hover_doc_epoch.wrapping_add(1);
    }

    /// Returns `(byte, ident_range)` for a navigable identifier directly under `pos` (excluding
    /// gutter, scrollbar, and blank space past line end).
    #[must_use]
    pub fn ident_at_window_point(&self, pos: Point<Pixels>) -> Option<(usize, Range<usize>)> {
        if self.language_hint == SourceLanguageKind::Unknown {
            return None;
        }
        let local_x = f32::from(pos.x) - f32::from(self.last_canvas_bounds.origin.x);
        if !self.last_canvas_bounds.contains(&pos) || self.is_in_scrollbar_hit_zone(local_x) {
            return None;
        }
        let (row, byte, in_gutter) = self.hit_test_point(pos);
        if in_gutter {
            return None;
        }
        let content_x = local_x - self.last_gutter_width_px + self.scroll_offset.x;
        if let Some(line) = self.visible_shaped_lines.iter().find(|l| l.row == row)
            && content_x > line.x_offset + f32::from(line.shaped.width)
        {
            return None;
        }
        let snap = self.state.snapshot();
        let range = navigable_identifier_at_byte(&snap, byte, self.language_hint)?;
        Some((byte, range))
    }

    /// Returns `(byte, span_range)` if `pos` is over a diagnostic span in the editor text area
    /// (used to trigger error tooltips on non-identifier tokens such as `()` or missing `;`).
    #[must_use]
    pub fn diagnostic_hover_target_at_window_point(
        &self,
        pos: Point<Pixels>,
    ) -> Option<(usize, Range<usize>)> {
        if self.state.diagnostics().is_empty() {
            return None;
        }
        let local_x = f32::from(pos.x) - f32::from(self.last_canvas_bounds.origin.x);
        if !self.last_canvas_bounds.contains(&pos) || self.is_in_scrollbar_hit_zone(local_x) {
            return None;
        }
        let (row, byte, in_gutter) = self.hit_test_point(pos);
        if in_gutter {
            return None;
        }
        let content_x = local_x - self.last_gutter_width_px + self.scroll_offset.x;
        if let Some(line) = self.visible_shaped_lines.iter().find(|l| l.row == row)
            && content_x
                > line.x_offset + f32::from(line.shaped.width) + self.last_viewport.char_advance
        {
            return None;
        }
        let diags = self.state.diagnostics_at_byte(byte);
        let narrowest = diags
            .into_iter()
            .min_by_key(|d| d.range.end.saturating_sub(d.range.start))?;
        let range = if narrowest.range.is_empty() {
            byte..byte.saturating_add(1)
        } else {
            narrowest.range.clone()
        };
        Some((byte, range))
    }

    /// Replaces the compilation / unresolved-symbol diagnostics rendered inline (red text, wavy
    /// underline, scrollbar ticks, hover) and invalidates the shaped line cache (`KOVA-076`).
    pub fn set_highlight_diagnostics(
        &mut self,
        diagnostics: Vec<HighlightDiagnostic>,
        cx: &mut Context<'_, Self>,
    ) {
        let before = self.state.diagnostics_revision();
        self.state.set_diagnostics(diagnostics);
        if self.state.diagnostics_revision() != before {
            cx.notify();
        }
    }

    /// Returns the highlight diagnostics of this editor view (`KOVA-076`).
    #[must_use]
    pub fn highlight_diagnostics(&self) -> &[HighlightDiagnostic] {
        self.state.diagnostics()
    }

    /// Monotonic diagnostics revision for [`ShapedLineCache`].
    #[must_use]
    pub const fn diagnostics_revision(&self) -> u64 {
        self.state.diagnostics_revision()
    }

    /// Computes normalized scrollbar diagnostic tick marks for `total_lines`.
    #[must_use]
    pub fn scrollbar_diagnostic_ticks(
        &self,
        total_lines: usize,
    ) -> Vec<state::ScrollbarDiagnosticTick> {
        self.state.scrollbar_diagnostic_ticks(total_lines)
    }

    fn recompute_hovered_link(&mut self) -> bool {
        let next = if !self.hover_link.modifier_held
            || self.scrollbar_drag.is_some()
            || self.is_selecting()
            || matches!(
                self.language_hint,
                SourceLanguageKind::Unknown | SourceLanguageKind::Sql
            ) {
            None
        } else if let Some(pos) = self.hover_link.last_position {
            let local_x = f32::from(pos.x) - f32::from(self.last_canvas_bounds.origin.x);
            if !self.last_canvas_bounds.contains(&pos) || self.is_in_scrollbar_hit_zone(local_x) {
                None
            } else {
                let (row, byte, in_gutter) = self.hit_test_point(pos);
                if in_gutter {
                    None
                } else {
                    let snap = self.state.snapshot();
                    navigable_identifier_at_byte(&snap, byte, self.language_hint)
                        .map(|byte_range| HoveredLink { row, byte_range })
                }
            }
        } else {
            None
        };
        if next == self.hover_link.link {
            false
        } else {
            self.hover_link.link = next;
            true
        }
    }

    /// Text of the primary selection, if it is not empty (*Evaluate Expression* prefill).
    #[must_use]
    pub fn primary_selection_text(&self) -> Option<String> {
        let range = self.state.selections().primary().range();
        if range.is_empty() {
            return None;
        }
        let snapshot = self.state.snapshot();
        snapshot
            .slice_bytes(range)
            .ok()
            .map(|slice| slice.to_string())
    }

    /// Entry point to debug/run: the one on the caret line, else for `.http` files the
    /// enclosing/first HTTP request, else the file's `main`, else its test class (`KOVA-041`/`KOVA-053`).
    #[must_use]
    pub fn debug_entry_point(&self) -> Option<EntryPoint> {
        let syntax = self.syntax.as_ref()?;
        let row = self.state.primary_point().0;
        if let Some(at_caret) = syntax.entry_point_at(row) {
            return Some(at_caret.clone());
        }
        if syntax.language() == kova_theme::SyntaxLanguage::Http {
            return syntax
                .entry_points()
                .iter()
                .rev()
                .find(|e| e.kind == kova_syntax::EntryPointKind::HttpRequest && e.line <= row)
                .or_else(|| syntax.entry_points().first())
                .cloned();
        }
        syntax
            .entry_points()
            .iter()
            .find(|e| {
                matches!(
                    e.kind,
                    kova_syntax::EntryPointKind::JavaMain | kova_syntax::EntryPointKind::KotlinMain
                )
            })
            .or_else(|| {
                syntax.entry_points().iter().find(|e| {
                    matches!(
                        e.kind,
                        kova_syntax::EntryPointKind::JvmTestClass
                            | kova_syntax::EntryPointKind::JsTestSuite
                            | kova_syntax::EntryPointKind::JsTestCase
                    )
                })
            })
            .cloned()
    }

    /// 0-based buffer row of the primary caret.
    #[must_use]
    pub fn caret_row(&self) -> usize {
        self.state.primary_point().0
    }

    /// Breakpoints and execution point painted in the gutter.
    #[must_use]
    pub const fn debug_gutter(&self) -> &DebugGutter {
        &self.debug_gutter
    }

    /// Replaces the debugger gutter decorations; scrolls the execution point into view when
    /// it moved.
    pub fn set_debug_gutter(&mut self, gutter: DebugGutter, cx: &mut Context<'_, Self>) {
        if gutter == self.debug_gutter {
            return;
        }
        let moved = gutter.execution_row.is_some()
            && gutter.execution_row != self.debug_gutter.execution_row;
        self.debug_gutter = gutter;
        if let (true, Some(row)) = (moved, self.debug_gutter.execution_row) {
            self.reveal_row(row);
        }
        cx.notify();
    }

    /// Inline diagnostics (red squiggles and gutter quick-fix lightbulbs) (`KOVA-081`).
    #[must_use]
    pub fn diagnostics(&self) -> &[EditorDiagnostic] {
        &self.diagnostics
    }

    /// Replaces the inline diagnostics shown in this editor view (`KOVA-081`).
    pub fn set_diagnostics(
        &mut self,
        diagnostics: Vec<EditorDiagnostic>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.diagnostics == diagnostics {
            return;
        }
        self.diagnostics = diagnostics;
        cx.notify();
    }

    /// Returns the first diagnostic on `row` eligible for a gutter Quick Fix lightbulb.
    #[must_use]
    pub fn quick_fix_row(&self, row: usize) -> Option<&EditorDiagnostic> {
        self.diagnostics
            .iter()
            .find(|d| d.row == row && d.has_quick_fix)
    }

    /// Git gutter and inline blame state for this editor (`KOVA-043`).
    #[must_use]
    pub const fn git(&self) -> &EditorGitState {
        &self.git
    }

    /// Enables or disables the inline Git blame annotation on the active line.
    pub fn set_inline_blame(&mut self, enabled: bool, cx: &mut Context<'_, Self>) {
        if self.git.inline_blame_enabled() != enabled {
            self.git.set_inline_blame(enabled);
            cx.notify();
        }
    }

    /// Attaches this editor to `rel_path` in `repo` and loads its `HEAD` base and blame on
    /// the background executor (`KOVA-043`).
    pub fn attach_git(
        &mut self,
        repo: Arc<GitRepository>,
        rel_path: String,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some((current_repo, current_path)) = self.git.file()
            && Arc::ptr_eq(&current_repo, &repo)
            && current_path == rel_path
        {
            return;
        }
        let epoch = self.git.attach(Arc::clone(&repo), rel_path.clone());
        self.load_git_base_and_blame(repo, rel_path, epoch, cx);
    }

    /// Reloads the `HEAD` base and blame after `HEAD` moved (for example after a commit).
    pub fn refresh_git_base(&mut self, cx: &mut Context<'_, Self>) {
        let Some((repo, rel_path)) = self.git.file() else {
            return;
        };
        let epoch = self.git.bump_epoch();
        self.load_git_base_and_blame(repo, rel_path, epoch, cx);
    }

    /// Synchronizes selections and caches after the underlying [`SharedBuffer`] was reloaded
    /// from disk (for example after switching Git branches).
    pub fn sync_reloaded_buffer(&mut self, cx: &mut Context<'_, Self>) {
        if self.state.sync_external_edits() {
            let snap = self.state.snapshot();
            self.last_emitted_version = snap.version();
            self.ensure_primary_cursor_visible();
            if self.find_bar.is_open() {
                self.find_bar.recompute(&snap, self.state.primary_head());
            }
            if self.language_hint == SourceLanguageKind::Sql {
                self.refresh_sql_entry_points();
            }
            self.schedule_git_diff(cx);
            cx.notify();
        }
    }

    fn load_git_base_and_blame(
        &mut self,
        repo: Arc<GitRepository>,
        rel_path: String,
        epoch: u64,
        cx: &mut Context<'_, Self>,
    ) {
        self.git_diff_task = None;
        let load = cx.background_executor().spawn(async move {
            let base = repo
                .head_contents(&rel_path)
                .ok()
                .flatten()
                .map_or_else(String::new, |bytes| {
                    String::from_utf8_lossy(&bytes).into_owned()
                });
            let blame = repo.blame(&rel_path).ok();
            (base, blame)
        });
        self.git_base_task = Some(cx.spawn(async move |this, cx| {
            let (base, blame) = load.await;
            let _ignored = this.update(cx, |editor, cx| {
                editor.git.set_base(epoch, Some(base));
                editor.git.set_blame(epoch, blame);
                editor.schedule_git_diff(cx);
                cx.notify();
            });
        }));
    }

    /// Schedules a single-flight background gutter diff for the current buffer version.
    pub fn schedule_git_diff(&mut self, cx: &mut Context<'_, Self>) {
        let snapshot = self.state.snapshot();
        let version = snapshot.version().as_u64();
        let Some((base, epoch)) = self.git.begin_diff(version) else {
            return;
        };
        let diff_job = cx.background_executor().spawn(async move {
            let current = snapshot.text();
            gutter_hunks(&base, &current)
        });
        self.git_diff_task = Some(cx.spawn(async move |this, cx| {
            let hunks = diff_job.await;
            let _ignored = this.update(cx, |editor, cx| {
                editor.git.finish_diff(version, epoch, hunks);
                if editor.state.snapshot().version().as_u64() != version {
                    editor.schedule_git_diff(cx);
                }
                cx.notify();
            });
        }));
    }

    /// Creates an [`EditorView`] initialized from an in-memory UTF-8 string.
    #[must_use]
    pub fn from_text(text: &str, cx: &mut Context<'_, Self>) -> Self {
        Self::new(Buffer::from_text(text), cx)
    }

    /// Creates an [`EditorView`] preloaded with the Phase 0 welcome buffer.
    #[must_use]
    pub fn welcome_demo(cx: &mut Context<'_, Self>) -> Self {
        Self::from_text(WELCOME_DEMO_TEXT, cx)
    }

    /// Returns an immutable $O(1)$ [`BufferSnapshot`] of the underlying buffer.
    #[must_use]
    pub fn snapshot(&self) -> BufferSnapshot {
        self.state.snapshot()
    }

    /// Returns the headless editing state (buffer, history, selections).
    #[must_use]
    pub const fn state(&self) -> &EditorState {
        &self.state
    }

    /// Returns a clone of the [`SharedBuffer`] handle backing this view.
    #[must_use]
    pub fn shared_buffer(&self) -> SharedBuffer {
        self.state.shared_buffer()
    }

    /// Returns whether this view belongs to the active split pane.
    #[must_use]
    pub const fn is_active_pane(&self) -> bool {
        matches!(self.pane_role, PaneRole::Active)
    }

    /// Marks this view as belonging to the active (or an inactive) split pane.
    pub fn set_active_pane(&mut self, active: bool, cx: &mut Context<'_, Self>) {
        let role = if active {
            PaneRole::Active
        } else {
            PaneRole::Inactive
        };
        if self.pane_role != role {
            self.pane_role = role;
            cx.notify();
        }
    }

    /// Moves the primary caret to the 1-based `(line, col)` and scrolls it into view.
    ///
    /// Used by *Structure* and *Problems* navigation; out-of-range positions are clamped.
    pub fn set_cursor_position(&mut self, line: usize, col: usize, cx: &mut Context<'_, Self>) {
        self.state.set_line_col(line, col);
        self.reveal_cursors();
        self.ensure_primary_cursor_visible();
        cx.notify();
    }

    /// Returns the total line count of the active buffer (`>= 1`).
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.state.snapshot().len_lines().max(1)
    }

    /// Returns the number of visual rows after folding (`>= 1`).
    #[must_use]
    pub fn visual_line_count(&self) -> usize {
        self.fold_map.visible_line_count(self.line_count()).max(1)
    }

    /// Returns the code-folding model of this view.
    #[must_use]
    pub const fn fold_map(&self) -> &FoldMap {
        &self.fold_map
    }

    /// Returns the latest syntax snapshot delivered by the background analysis, if any.
    #[must_use]
    pub const fn syntax(&self) -> Option<&Arc<EditorSyntax>> {
        self.syntax.as_ref()
    }

    /// Returns the monotonic syntax revision (bumped on every [`Self::set_syntax`]).
    #[must_use]
    pub const fn syntax_revision(&self) -> u64 {
        self.syntax_revision
    }

    /// Installs a fresh syntax snapshot (or clears it for plain-text files).
    ///
    /// Older snapshots keep painting until this is called (*stale syntax fallback*); collapsed
    /// folds are re-anchored on the new candidates once they match the current buffer.
    pub fn set_syntax(&mut self, syntax: Option<Arc<EditorSyntax>>, cx: &mut Context<'_, Self>) {
        if let Some(fresh) = syntax.as_ref()
            && fresh.snapshot().version() == self.state.snapshot().version()
        {
            self.fold_map.reconcile(fresh.folds());
        }
        if syntax.is_none() {
            self.fold_map.unfold_all();
        }
        self.syntax = syntax;
        self.syntax_revision = self.syntax_revision.wrapping_add(1);
        if self.language_hint == SourceLanguageKind::Sql {
            self.refresh_sql_entry_points();
        }
        cx.notify();
    }

    /// Replaces the SQL gutter `▶` entry points (`KOVA-068`) without touching `syntax`.
    pub fn set_sql_entry_points(
        &mut self,
        entry_points: Vec<EntryPoint>,
        cx: &mut Context<'_, Self>,
    ) {
        self.sql_entry_points = entry_points;
        cx.notify();
    }

    /// Recomputes SQL gutter `▶` entry points from the current buffer when `language_hint == Sql`.
    pub fn refresh_sql_entry_points(&mut self) {
        if self.language_hint != SourceLanguageKind::Sql {
            self.sql_entry_points.clear();
            return;
        }
        let snapshot = self.state.snapshot();
        let text = snapshot.text();
        self.sql_entry_points = crate::database::console::sql_entry_points(&text);
    }

    /// Returns the gutter `▶` entry point anchored at `row`, checking both syntax and SQL statements.
    pub(crate) fn entry_point_at(&self, row: usize) -> Option<&EntryPoint> {
        self.syntax
            .as_ref()
            .and_then(|s| s.entry_point_at(row))
            .or_else(|| {
                let idx = self.sql_entry_points.partition_point(|e| e.line < row);
                self.sql_entry_points.get(idx).filter(|e| e.line == row)
            })
    }

    pub(crate) fn set_fold_pills(&mut self, pills: Vec<(Bounds<Pixels>, usize)>) {
        self.fold_pills = pills;
    }

    /// Expands every collapsed region hiding a caret, so the caret is never invisible.
    fn reveal_cursors(&mut self) {
        if self.fold_map.is_empty() {
            return;
        }
        let snapshot = self.state.snapshot();
        for row in self.active_lines(&snapshot) {
            self.fold_map.reveal_line(row);
        }
    }

    /// After collapsing, moves a caret hidden inside a fold to the end of the fold header.
    fn park_cursors_after_fold(&mut self) {
        let snapshot = self.state.snapshot();
        let hidden_header = self.active_lines(&snapshot).into_iter().find_map(|row| {
            match self.fold_map.buffer_to_visual_line(row) {
                VisualLineMapping::HiddenInsideFold {
                    header_buffer_line, ..
                } => Some(header_buffer_line),
                VisualLineMapping::Visible(_) => None,
            }
        });
        if let Some(header) = hidden_header {
            self.state.set_line_col(header + 1, usize::MAX);
        }
    }

    fn fold_candidates(&self) -> &[folding::FoldCandidate] {
        self.syntax.as_ref().map_or(&[], |s| s.folds())
    }

    /// Toggles the fold whose header is `row` (gutter chevron click).
    fn toggle_fold_row(&mut self, row: usize) -> bool {
        if self.fold_map.is_collapsed_at(row) {
            return self.fold_map.expand_at(row);
        }
        if !self.syntax.as_ref().is_some_and(|s| s.has_fold_at(row)) {
            return false;
        }
        let candidates = self.fold_candidates().to_vec();
        let changed = self.fold_map.toggle_fold_at(row, &candidates);
        self.park_cursors_after_fold();
        changed
    }

    /// Runs a fold command at the primary caret and repaints.
    fn fold_command(
        &mut self,
        window: &Window,
        cx: &mut Context<'_, Self>,
        command: impl FnOnce(&mut FoldMap, usize, &[folding::FoldCandidate]) -> bool,
    ) {
        let started = Instant::now();
        self.reset_cursor_blink(window, cx);
        let row = self.state.primary_point().0;
        let candidates = self.fold_candidates().to_vec();
        if command(&mut self.fold_map, row, &candidates) {
            self.park_cursors_after_fold();
        }
        self.finish_input(started, true, cx);
    }

    fn fold_at_cursor_action(
        &mut self,
        _: &actions::FoldAtCursor,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.fold_command(window, cx, |map, row, candidates| {
            map.fold_at(row, candidates)
        });
    }

    fn unfold_at_cursor_action(
        &mut self,
        _: &actions::UnfoldAtCursor,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.fold_command(window, cx, |map, row, _| map.unfold_at(row));
    }

    fn toggle_fold_action(
        &mut self,
        _: &actions::ToggleFold,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.fold_command(window, cx, FoldMap::toggle_fold_at);
    }

    fn fold_all_action(
        &mut self,
        _: &actions::FoldAll,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.fold_command(window, cx, |map, _, candidates| map.fold_all(candidates));
    }

    fn unfold_all_action(
        &mut self,
        _: &actions::UnfoldAll,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.fold_command(window, cx, |map, _, _| map.unfold_all());
    }

    fn run_entry_point_action(
        &mut self,
        _: &actions::RunEntryPointAtCursor,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let row = self.state.primary_point().0;
        if let Some(entry) = self
            .syntax
            .as_ref()
            .and_then(|s| s.entry_point_at(row))
            .cloned()
        {
            cx.emit(EditorEvent::RunEntryPoint(Box::new(entry)));
        }
    }

    /// Returns the 1-based `(line, column)` of the primary cursor for status-bar display.
    #[must_use]
    pub fn primary_cursor_position(&self) -> (usize, usize) {
        self.state.primary_line_col()
    }

    /// Returns the number of active cursors (`>= 1`).
    #[must_use]
    pub fn cursor_count(&self) -> usize {
        self.state.cursor_count()
    }

    /// Returns the active font size in logical pixels.
    #[must_use]
    pub const fn font_size_px(&self) -> f32 {
        self.font_size_px
    }

    /// Returns the editor font family.
    #[must_use]
    pub fn font_family(&self) -> &str {
        self.font_family.as_ref()
    }

    /// Applies `editor.font_family` / `editor.font_size` from `settings.toml` (`KOVA-029`).
    ///
    /// The size is clamped to `6.0..=72.0`; shaped lines are invalidated and the row height
    /// is re-quantized for the new size.
    pub fn set_font(&mut self, family: &str, size_px: f32, cx: &mut Context<'_, Self>) {
        let size = if size_px.is_finite() {
            size_px.clamp(6.0, 72.0)
        } else {
            DEFAULT_EDITOR_FONT_SIZE_PX
        };
        let family = family.trim();
        let family_changed = !family.is_empty() && family != self.font_family.as_ref();
        if !family_changed && (size - self.font_size_px).abs() < f32::EPSILON {
            return;
        }
        if family_changed {
            self.font_family = SharedString::from(family.to_owned());
            self.resolved_font_family = None;
        }
        self.font_size_px = size;
        self.last_viewport.line_height = ViewportMetrics::quantized_line_height(size);
        self.line_cache = ShapedLineCache::default();
        cx.notify();
    }

    /// Returns the current scroll offset `(x, y)` in logical pixels.
    #[must_use]
    pub const fn scroll_offset(&self) -> Point<f32> {
        self.scroll_offset
    }

    /// Returns the zero-based buffer line index at the top edge of the viewport.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped scroll_offset.y / line_height is guaranteed non-negative and bounded"
    )]
    pub fn scroll_top_line(&self) -> usize {
        let lh = self.last_viewport.line_height.max(1.0);
        let clamped_y = self
            .last_viewport
            .clamp_scroll_y(self.scroll_offset.y, self.visual_line_count());
        let visual_row = (clamped_y / lh).floor().max(0.0) as usize;
        self.fold_map.visual_to_buffer_line(visual_row)
    }

    /// Returns the most recent input-dispatch latency stats.
    #[must_use]
    pub const fn input_latency(&self) -> InputLatencyStats {
        self.input_latency
    }

    /// Scrolls the viewport by `(delta_x, delta_y)` in logical pixels, clamping to buffer bounds.
    pub fn scroll_by(&mut self, delta_x: Pixels, delta_y: Pixels, cx: &mut Context<'_, Self>) {
        let total_lines = self.visual_line_count();
        let next_x = self
            .last_viewport
            .clamp_scroll_x(self.scroll_offset.x + f32::from(delta_x), self.max_scroll_x);
        let next_y = self
            .last_viewport
            .clamp_scroll_y(self.scroll_offset.y + f32::from(delta_y), total_lines);

        if (next_x - self.scroll_offset.x).abs() > f32::EPSILON
            || (next_y - self.scroll_offset.y).abs() > f32::EPSILON
        {
            self.scroll_offset = Point::new(next_x, next_y);
            cx.notify();
        }
    }

    /// Scrolls the viewport so `line_idx` (0-based) sits at the top edge of the view.
    #[allow(
        clippy::cast_precision_loss,
        reason = "line index fits cleanly within f32 mantissa"
    )]
    pub fn scroll_to_line(&mut self, line_idx: usize, cx: &mut Context<'_, Self>) {
        let line_idx = line_idx.min(self.line_count().saturating_sub(1));
        self.fold_map.reveal_line(line_idx);
        let total_lines = self.visual_line_count();
        let visual = self.fold_map.visual_row_of(line_idx);
        let target_y =
            (visual.min(total_lines.saturating_sub(1)) as f32) * self.last_viewport.line_height;
        self.scroll_offset.y = self.last_viewport.clamp_scroll_y(target_y, total_lines);
        cx.notify();
    }

    /// Places the caret at the 1-based `line` / `column` (characters, clamped to the
    /// buffer; column `1` when `None`) and centers that line vertically in the viewport
    /// (`kova <file>:<line>:<column>`, `KOVA-016`).
    #[allow(
        clippy::cast_precision_loss,
        reason = "line index fits cleanly within f32 mantissa"
    )]
    pub fn go_to_line_column(
        &mut self,
        line: usize,
        column: Option<usize>,
        cx: &mut Context<'_, Self>,
    ) {
        self.state.set_line_col(line, column.unwrap_or(1));
        self.reveal_cursors();
        let row = line
            .saturating_sub(1)
            .min(self.line_count().saturating_sub(1));
        let row = self.fold_map.visual_row_of(row);
        let total_lines = self.visual_line_count();
        let lh = self.last_viewport.line_height.max(1.0);
        let target = row as f32 * lh - (self.last_viewport.viewport_height - lh) / 2.0;
        self.scroll_offset.y = self.last_viewport.clamp_scroll_y(target, total_lines);
        self.ensure_primary_cursor_visible();
        self.emit_if_cursor_moved(cx);
        cx.notify();
    }

    pub(crate) fn editor_font(&self) -> Font {
        let family = self
            .resolved_font_family
            .clone()
            .unwrap_or_else(|| self.font_family.clone());
        Font {
            family,
            features: FontFeatures::default(),
            fallbacks: Some(FontFallbacks::from_fonts(vec![
                "Menlo".to_owned(),
                "Monaco".to_owned(),
                "SF Mono".to_owned(),
                "Cascadia Mono".to_owned(),
                "ui-monospace".to_owned(),
                "monospace".to_owned(),
            ])),
            weight: FontWeight::NORMAL,
            style: FontStyle::Normal,
        }
    }

    pub(crate) fn gutter_font(&self, bold: bool) -> Font {
        let family = self
            .resolved_font_family
            .clone()
            .unwrap_or_else(|| self.font_family.clone());
        Font {
            family,
            features: FontFeatures(Arc::new(vec![("tnum".to_owned(), 1)])),
            fallbacks: Some(FontFallbacks::from_fonts(vec![
                "Menlo".to_owned(),
                "Monaco".to_owned(),
                "SF Mono".to_owned(),
                "ui-monospace".to_owned(),
                "monospace".to_owned(),
            ])),
            weight: if bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            },
            style: FontStyle::Normal,
        }
    }

    pub(crate) fn active_lines(&self, snapshot: &BufferSnapshot) -> SmallVec<[usize; 4]> {
        let mut rows = SmallVec::<[usize; 4]>::new();
        for sel in self.state.selections().as_slice() {
            let head = snapshot.clamp_byte_to_char_boundary(sel.head().min(snapshot.len_bytes()));
            if let Ok(pt) = snapshot.byte_to_point(head)
                && !rows.contains(&pt.row)
            {
                rows.push(pt.row);
            }
        }
        rows
    }

    pub(crate) const fn line_cache_mut(&mut self) -> &mut ShapedLineCache<ShapedLine> {
        &mut self.line_cache
    }

    pub(crate) fn line_scratch_mut(&mut self) -> &mut String {
        &mut self.line_scratch
    }

    pub(crate) fn update_layout_metrics(&mut self, metrics: ViewportMetrics, gutter_width_px: f32) {
        self.last_viewport = metrics;
        self.last_gutter_width_px = gutter_width_px;
    }

    pub(crate) fn set_scroll_bounds_and_clamp(&mut self, max_scroll_x: f32, clamped_scroll_y: f32) {
        self.max_scroll_x = max_scroll_x.max(0.0);
        self.scroll_offset.x = self
            .last_viewport
            .clamp_scroll_x(self.scroll_offset.x, self.max_scroll_x);
        self.scroll_offset.y = clamped_scroll_y;
    }

    /// Returns the GPUI focus handle of this editor.
    #[must_use]
    pub const fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// Returns the window-space rectangle of the caret at `byte` (`KOVA-052`).
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "visual row indices fit cleanly within f32 mantissa"
    )]
    pub fn caret_window_rect_at(&self, byte: usize) -> Option<CaretWindowRect> {
        if f32::from(self.last_canvas_bounds.size.width) <= 0.0
            || f32::from(self.last_canvas_bounds.size.height) <= 0.0
        {
            return None;
        }
        let snap = self.state.snapshot();
        let clamped = snap.clamp_byte_to_char_boundary(byte.min(snap.len_bytes()));
        let pt = snap.byte_to_point(clamped).ok()?;
        let visual_row = self.fold_map.visual_row_of(pt.row);
        let lh = self.last_viewport.line_height.max(1.0);
        let x = f32::from(self.last_canvas_bounds.origin.x) + self.x_for_row_col(pt.row, pt.column);
        let y = f32::from(self.last_canvas_bounds.origin.y) + (visual_row as f32) * lh
            - self.scroll_offset.y;
        Some(CaretWindowRect {
            x,
            y,
            line_height: lh,
        })
    }

    /// Returns `true` when `point` (window coordinates) lies inside the editor canvas.
    #[must_use]
    pub fn contains_window_point(&self, point: Point<Pixels>) -> bool {
        self.last_canvas_bounds.contains(&point)
    }

    /// Returns the window-space rectangle of the primary caret (`KOVA-052`).
    #[must_use]
    pub fn primary_caret_window_rect(&self) -> Option<CaretWindowRect> {
        self.caret_window_rect_at(self.state.primary_head())
    }

    /// Applies an accepted code-completion [`CompletionInsertion`] (together with any non-conflicting
    /// `additional_text_edits` such as LSP auto-imports) as one atomic Undo transaction (`KOVA-052`).
    pub fn apply_completion_insertion(
        &mut self,
        replace_range: Range<usize>,
        insertion: &CompletionInsertion,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.state.is_read_only() {
            return false;
        }
        let started = Instant::now();
        self.reset_cursor_blink(window, cx);
        self.state.sync_external_edits();

        let snap = self.state.snapshot();
        let lines_before = snap.len_lines();
        let row_before = snap
            .byte_to_point(replace_range.start.min(snap.len_bytes()))
            .map_or(0, |p| p.row);
        let composed = kova_core::completion::compose_completion_edits(
            &snap,
            replace_range,
            &insertion.text,
            insertion.cursor_offset_in_text,
            &insertion.additional_text_edits,
        );
        let all_edits = composed.edits;

        let changed = self
            .state
            .apply_edits(&all_edits, kova_buffer::EditOrigin::Compound);
        if changed {
            self.state.set_caret(composed.caret_after);

            let lines_after = self.state.snapshot().len_lines();
            if lines_after != lines_before {
                let delta = isize::try_from(lines_after)
                    .unwrap_or(isize::MAX)
                    .saturating_sub(isize::try_from(lines_before).unwrap_or(isize::MAX));
                self.fold_map.shift_after_edit(row_before, delta);
            }
        }
        self.finish_input(started, changed, cx);
        changed
    }

    /// Applies Quick Fix [`CompletionTextEdit`]s as one atomic Undo transaction (`KOVA-081`).
    pub fn apply_quick_fix_edits(
        &mut self,
        edits: &[CompletionTextEdit],
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.state.is_read_only() || edits.is_empty() {
            return false;
        }
        let started = Instant::now();
        self.reset_cursor_blink(window, cx);
        self.state.sync_external_edits();

        let snap = self.state.snapshot();
        let lines_before = snap.len_lines();
        let fallback_caret = self.state.primary_head();
        let row_before = snap
            .byte_to_point(fallback_caret.min(snap.len_bytes()))
            .map_or(0, |p| p.row);
        let composed = compose_quick_fix_edits(&snap, edits, fallback_caret);
        if composed.edits.is_empty() {
            return false;
        }

        let changed = self
            .state
            .apply_edits(&composed.edits, kova_buffer::EditOrigin::Compound);
        if changed {
            self.state.set_caret(composed.caret_after);
            let lines_after = self.state.snapshot().len_lines();
            if lines_after != lines_before {
                let delta = isize::try_from(lines_after)
                    .unwrap_or(isize::MAX)
                    .saturating_sub(isize::try_from(lines_before).unwrap_or(isize::MAX));
                self.fold_map.shift_after_edit(row_before, delta);
            }
        }
        self.finish_input(started, changed, cx);
        changed
    }

    /// Rows of the *Refactor This...* popup for the current caret / selection (`KOVA-084`).
    #[must_use]
    pub fn refactor_menu(
        &self,
        platform: kova_core::Platform,
    ) -> Vec<kova_core::refactor::RefactorMenuItem> {
        self.state.refactor_menu(self.language_hint, platform)
    }

    /// Plans and applies a local refactoring as one Undo step (`KOVA-084`). Returns the status
    /// message on success, or the reason the refactoring cannot run.
    ///
    /// # Errors
    ///
    /// Returns the human readable reason when the editor is read-only or the refactoring does
    /// not apply at the caret / selection.
    pub fn run_refactor(
        &mut self,
        kind: kova_core::refactor::RefactorKind,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        if self.state.is_read_only() {
            return Err("The file is read-only".to_owned());
        }
        self.state.sync_external_edits();
        let plan = self
            .state
            .plan_refactor(kind, self.language_hint)
            .map_err(|e| e.message().to_owned())?;
        let mut applied = false;
        self.run_edit(window, cx, |state, _| {
            applied = state.apply_refactor_plan(&plan);
            applied
        });
        if applied {
            Ok(plan.summary)
        } else {
            Err("The refactoring produced no changes".to_owned())
        }
    }

    pub(crate) const fn selections(&self) -> &SelectionSet {
        self.state.selections()
    }

    /// Caret kind for the current Vim state ([`CursorRenderKind::Bar`] without Vim).
    #[must_use]
    pub fn cursor_render_kind(&self) -> CursorRenderKind {
        self.vim
            .as_ref()
            .map_or(CursorRenderKind::Bar, VimBridge::cursor_render_kind)
    }

    /// Whether modal Vim editing is enabled for this view.
    #[must_use]
    pub const fn is_vim_enabled(&self) -> bool {
        self.vim.is_some()
    }

    /// Whether Vim owns plain keys right now (enabled and not in `INSERT`).
    #[must_use]
    pub fn vim_owns_keys(&self) -> bool {
        self.vim.as_ref().is_some_and(VimBridge::owns_keys)
    }

    /// Vim status for the status bar (`None` when Vim is disabled).
    #[must_use]
    pub fn vim_status(&self) -> Option<kova_core::vim::VimStatus> {
        self.vim.as_ref().map(VimBridge::status)
    }

    /// Enables (starting in `NORMAL` on the current caret) or disables modal Vim editing.
    /// Buffers, scroll offset, cursors and undo history are untouched.
    pub fn set_vim_enabled(&mut self, enabled: bool, cx: &mut Context<'_, Self>) {
        if enabled == self.vim.is_some() {
            return;
        }
        self.vim = if enabled {
            self.state.sync_external_edits();
            Some(VimBridge::new(&mut self.state))
        } else {
            None
        };
        cx.notify();
    }

    /// Feeds one key to the Vim engine (see [`VimBridge::handle_key`]).
    pub fn handle_vim_key(
        &mut self,
        stroke: kova_core::KeyStroke,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> VimKeyResult {
        let Some(vim) = self.vim.as_mut() else {
            return VimKeyResult::PassThrough;
        };
        let started = Instant::now();
        let result = vim.handle_key(&mut self.state, stroke);
        if matches!(result, VimKeyResult::Handled { .. }) {
            self.reset_cursor_blink(window, cx);
            self.finish_input(started, true, cx);
        }
        result
    }

    /// Returns the Vim engine to `NORMAL` mode (no-op without Vim).
    pub fn force_vim_normal(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(vim) = self.vim.as_mut() {
            vim.force_normal(&mut self.state);
            cx.notify();
        }
    }

    fn vim_text_input(&mut self, text: &str, started: Instant, cx: &mut Context<'_, Self>) {
        if let Some(vim) = self.vim.as_mut() {
            let _ = vim.handle_text_input(&mut self.state, text);
        }
        self.finish_input(started, true, cx);
    }

    /// `Cmd+D` / `Ctrl+D`: duplicate the current line(s) or selection.
    pub fn duplicate_lines(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.duplicate_lines_or_selections());
    }

    /// `Shift+Enter`: insert an indented new line below the current line without splitting it.
    pub fn start_new_line(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.start_new_line());
    }

    /// `Cmd+Alt+Enter` / `Ctrl+Alt+Enter`: insert an indented new line above the current line.
    pub fn start_new_line_before(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.start_new_line_before());
    }

    /// `Ctrl+Shift+J`: join the current line with the next line.
    pub fn join_lines(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.join_lines());
    }

    /// `Cmd+Shift+U` / `Ctrl+Shift+U`: toggle uppercase/lowercase on selection or word.
    pub fn toggle_case(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.toggle_case());
    }

    /// `Ctrl+M` / `Ctrl+Shift+M`: move caret to the matching opening or closing brace.
    pub fn jump_to_matching_brace(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.jump_to_matching_brace());
    }

    /// `Cmd+/` / `Ctrl+/`: toggle the line comment `prefix` on the selected lines.
    pub fn toggle_line_comment(
        &mut self,
        prefix: &str,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.run_edit(window, cx, |state, _| state.toggle_line_comment(prefix));
    }

    /// `Ctrl+G` (macOS) / `Alt+J` (Linux): add a selection for the next occurrence.
    pub fn add_next_occurrence(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.add_next_occurrence());
    }

    /// `Ctrl+Shift+G` (macOS) / `Alt+Shift+J` (Linux): remove the last added occurrence.
    pub fn unselect_occurrence(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.unselect_occurrence());
    }

    /// `Ctrl+Cmd+G` (macOS) / `Ctrl+Alt+Shift+J` (Linux): select all occurrences in the file.
    pub fn select_all_occurrences(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.select_all_occurrences());
    }

    /// `Cmd+Backspace` (macOS) / `Ctrl+Y` (Linux): delete the full line(s) at active cursors.
    pub fn delete_lines(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.delete_lines());
    }

    /// `Cmd+Alt+/` (macOS) / `Ctrl+Shift+/` (Linux): toggle block comment around selection/caret.
    pub fn toggle_block_comment(
        &mut self,
        open: &str,
        close: &str,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.run_edit(window, cx, |state, _| {
            state.toggle_block_comment(open, close)
        });
    }

    /// `Alt+Shift+Up/Down`: swap current line or selected block with adjacent line.
    pub fn move_lines(&mut self, up: bool, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.move_lines(up));
    }

    /// `Alt+Up` (macOS) / `Ctrl+W` (Linux): expand selection outward using AST/fallback.
    pub fn extend_selection(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        let syntax = self.syntax.clone();
        self.run_edit(window, cx, |state, _| {
            state.extend_selection(syntax.as_deref())
        });
    }

    /// `Alt+Down` (macOS) / `Ctrl+Shift+W` (Linux): shrink selection back to previous scope.
    pub fn shrink_selection(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.shrink_selection());
    }

    /// `Cmd+Alt+L` (macOS) / `Ctrl+Alt+L` (Linux): reformat code indentation & trailing spaces.
    pub fn reformat_code(
        &mut self,
        indent_width: usize,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        let lang = self.language_hint;
        let use_brace_reformat = self.syntax.as_ref().is_some_and(|s| {
            matches!(
                s.language(),
                kova_theme::SyntaxLanguage::Json | kova_theme::SyntaxLanguage::Groovy
            )
        });
        self.run_edit(window, cx, |state, _| {
            if use_brace_reformat {
                state.reformat_code_with_braces(true, indent_width)
            } else {
                state.reformat_code(lang, indent_width)
            }
        });
    }

    /// Collapse the fold region at the primary caret (`Cmd+-` / `Ctrl+-`).
    pub fn fold_region(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.fold_command(window, cx, |map, row, candidates| {
            map.fold_at(row, candidates)
        });
    }

    /// Expand the fold region at the primary caret (`Cmd+=` / `Ctrl+=`).
    pub fn unfold_region(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.fold_command(window, cx, |map, row, _| map.unfold_at(row));
    }

    /// Collapse all fold regions in the file (`Cmd+Shift+-` / `Ctrl+Shift+-`).
    pub fn fold_all(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.fold_command(window, cx, |map, _, candidates| map.fold_all(candidates));
    }

    /// Expand all fold regions in the file (`Cmd+Shift+=` / `Ctrl+Shift+=`).
    pub fn unfold_all(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.fold_command(window, cx, |map, _, _| map.unfold_all());
    }

    /// Closes an open Find/Replace bar, or collapses multi-cursors/selection.
    pub fn escape_editor(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.find_bar.is_open() {
            self.close_find_bar(true, window, cx);
            return;
        }
        self.run_edit(window, cx, |state, _| {
            state.escape();
            false
        });
    }

    // --------------------------------------------------------- inline Find / Replace

    /// Whether the inline Find/Replace bar is currently open.
    #[must_use]
    pub const fn is_find_bar_open(&self) -> bool {
        self.find_bar.is_open()
    }

    /// Whether keyboard focus currently sits inside the inline Find/Replace bar.
    #[must_use]
    pub fn has_find_bar_focus(&self, window: &Window) -> bool {
        self.find_bar.is_open() && self.find_focus_handle.is_focused(window)
    }

    /// Returns the headless Find/Replace bar state.
    #[must_use]
    pub const fn find_bar(&self) -> &FindBarState {
        &self.find_bar
    }

    /// Opens the inline Find (`replace = false`) or Replace (`replace = true`) bar.
    pub fn open_find_bar(
        &mut self,
        replace: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let prefill = self.primary_selection_text().filter(|s| !s.contains('\n'));
        let snapshot = self.state.snapshot();
        let caret = self.state.primary_head();
        self.find_bar
            .open(replace, prefill.as_deref(), &snapshot, caret);
        window.focus(&self.find_focus_handle);
        cx.notify();
    }

    /// Closes the inline Find/Replace bar, optionally restoring focus to the editor canvas.
    pub fn close_find_bar(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.find_bar.close();
        if restore_focus {
            window.focus(&self.focus_handle);
        }
        cx.notify();
    }

    /// Focuses either the `Find` or `Replace` field inside the inline bar.
    pub(crate) fn focus_find_field(
        &mut self,
        field: FindBarField,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.find_bar.set_focus_field(field);
        window.focus(&self.find_focus_handle);
        cx.notify();
    }

    /// Toggles `Aa` case sensitivity and jumps to the nearest match.
    pub(crate) fn toggle_find_case_sensitive(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let snapshot = self.state.snapshot();
        let caret = self.state.primary_head();
        self.find_bar.toggle_case_sensitive(&snapshot, caret);
        if let Some(range) = self.find_bar.current_match_range() {
            self.select_find_range(range);
        }
        window.focus(&self.find_focus_handle);
        cx.notify();
    }

    /// Jumps to the next search match (`Cmd+G` / `F3`).
    pub fn find_next(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        let snapshot = self.state.snapshot();
        let caret = self.state.primary_head();
        if let Some(range) = self.find_bar.step(true, &snapshot, caret) {
            self.select_find_range(range);
        }
        cx.notify();
    }

    /// Jumps to the previous search match (`Cmd+Shift+G` / `Shift+F3`).
    pub fn find_prev(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        let snapshot = self.state.snapshot();
        let caret = self.state.primary_head();
        if let Some(range) = self.find_bar.step(false, &snapshot, caret) {
            self.select_find_range(range);
        }
        cx.notify();
    }

    /// Replaces the currently active match and advances to the next match.
    pub fn replace_current_match(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.state.is_read_only() {
            return;
        }
        let snapshot = self.state.snapshot();
        let caret = self.state.primary_head();
        let target = self
            .find_bar
            .current_match_range()
            .or_else(|| self.find_bar.step(true, &snapshot, caret));
        let Some(range) = target else {
            return;
        };
        let replacement = self.find_bar.replace_input().text().to_owned();
        let next_prefer = range.start + replacement.len();
        self.run_edit(window, cx, |state, _| {
            state.apply_edits(
                &[TextEdit::new(range, replacement.as_str())],
                kova_buffer::EditOrigin::Compound,
            )
        });
        let post = self.state.snapshot();
        self.find_bar.recompute(&post, next_prefer);
        if let Some(next_range) = self.find_bar.current_match_range() {
            self.select_find_range(next_range);
        }
        cx.notify();
    }

    /// Replaces every match in the document in a single undo transaction.
    pub fn replace_all_matches(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.state.is_read_only() {
            return;
        }
        let snapshot = self.state.snapshot();
        self.find_bar
            .recompute(&snapshot, self.state.primary_head());
        if self.find_bar.matches().is_empty() {
            return;
        }
        let replacement = self.find_bar.replace_input().text().to_owned();
        let edits: Vec<TextEdit> = self
            .find_bar
            .matches()
            .iter()
            .cloned()
            .map(|r| TextEdit::new(r, replacement.as_str()))
            .collect();
        self.run_edit(window, cx, |state, _| {
            state.apply_edits(&edits, kova_buffer::EditOrigin::Compound)
        });
        let post = self.state.snapshot();
        self.find_bar.recompute(&post, self.state.primary_head());
        cx.notify();
    }

    /// Handles a keystroke while the inline Find/Replace bar holds focus.
    pub fn handle_find_bar_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.find_bar.is_open() {
            return false;
        }
        let prev_query = self.find_bar.find_input().text().to_owned();
        match self
            .find_bar
            .handle_key(keystroke, cfg!(target_os = "macos"))
        {
            FindKeyOutcome::Ignored => false,
            FindKeyOutcome::Close => {
                self.close_find_bar(true, window, cx);
                true
            }
            FindKeyOutcome::OpenFind => {
                self.open_find_bar(false, window, cx);
                true
            }
            FindKeyOutcome::OpenReplace => {
                self.open_find_bar(true, window, cx);
                true
            }
            FindKeyOutcome::FindNext => {
                self.find_next(window, cx);
                true
            }
            FindKeyOutcome::FindPrev => {
                self.find_prev(window, cx);
                true
            }
            FindKeyOutcome::ReplaceCurrent => {
                self.replace_current_match(window, cx);
                true
            }
            FindKeyOutcome::ReplaceAll => {
                self.replace_all_matches(window, cx);
                true
            }
            FindKeyOutcome::Consumed => {
                if self.find_bar.find_input().text() != prev_query {
                    let snapshot = self.state.snapshot();
                    let caret = self.state.primary_head();
                    self.find_bar.recompute(&snapshot, caret);
                    if let Some(range) = self.find_bar.current_match_range() {
                        self.select_find_range(range);
                    }
                }
                cx.notify();
                true
            }
        }
    }

    fn select_find_range(&mut self, range: Range<usize>) {
        self.state.set_selection(range.start, range.end);
        self.reveal_cursors();
        self.ensure_primary_cursor_visible();
    }

    pub(crate) const fn is_cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    pub(crate) fn marked_range(&self) -> Option<Range<usize>> {
        self.state.marked_range()
    }

    pub(crate) fn visible_shaped_lines(&self) -> &[VisibleShapedLine] {
        &self.visible_shaped_lines
    }

    /// Stores the canvas bounds and the shaped lines of the current `visible_range` only
    /// (replaced on every prepaint, so memory stays $O(\text{viewport})$).
    pub(crate) fn set_render_cache(
        &mut self,
        bounds: Bounds<Pixels>,
        visible_shaped_lines: Vec<VisibleShapedLine>,
    ) {
        self.last_canvas_bounds = bounds;
        self.visible_shaped_lines = visible_shaped_lines;
    }

    pub(crate) const fn is_scrollbar_active(&self) -> bool {
        self.scrollbar_hovered || self.scrollbar_drag.is_some()
    }

    /// Returns the x position (relative to the canvas origin) of byte column `col` in `row`,
    /// using the shaped line when visible and a monospace estimate otherwise.
    #[allow(
        clippy::cast_precision_loss,
        reason = "column counts fit cleanly within f32 mantissa"
    )]
    fn x_for_row_col(&self, row: usize, col: usize) -> f32 {
        let base = self.last_gutter_width_px - self.scroll_offset.x;
        if let Some(line) = self.visible_shaped_lines.iter().find(|l| l.row == row) {
            let rel = col
                .saturating_sub(line.byte_start)
                .min(line.shaped.text.len());
            return base + line.x_offset + f32::from(line.shaped.x_for_index(rel));
        }
        let snap = self.state.snapshot();
        let line_start = snap
            .rope()
            .line_to_byte(row.min(snap.len_lines().saturating_sub(1)));
        let chars = snap
            .slice_bytes(line_start..snap.clamp_byte_to_char_boundary(line_start + col))
            .map_or(col, |s| s.len_chars());
        base + chars as f32 * self.last_viewport.char_advance
    }

    fn handle_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.cancel_hover_doc_timer();
        cx.emit(EditorEvent::HoverDismissRequested);
        cx.emit(EditorEvent::Scrolled);
        let line_step = px(self.last_viewport.line_height * SCROLL_LINES_MULTIPLIER);
        let pixel_delta = event.delta.pixel_delta(line_step);
        // In GPUI, scrolling down yields negative delta.y, so negate to advance viewport downward.
        self.scroll_by(-pixel_delta.x, -pixel_delta.y, cx);
    }

    fn is_in_scrollbar_hit_zone(&self, local_x: f32) -> bool {
        let total_width = self.last_gutter_width_px + self.last_viewport.viewport_width;
        let hit_left = total_width - SCROLLBAR_HIT_WIDTH_PX - SCROLLBAR_RIGHT_MARGIN_PX;
        local_x >= hit_left && local_x <= total_width + SCROLLBAR_RIGHT_MARGIN_PX
    }

    /// Makes the caret solid and restarts the `530 ms` blink loop.
    ///
    /// The loop stops on its own when the editor loses focus or a newer reset happens,
    /// so an unfocused editor causes no background wake-ups.
    fn reset_cursor_blink(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.cursor_visible = true;
        self.blink_epoch = self.blink_epoch.wrapping_add(1);
        let epoch = self.blink_epoch;
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(CURSOR_BLINK_INTERVAL).await;
                let keep_going = this
                    .update_in(cx, |editor, window, cx| {
                        if editor.blink_epoch != epoch {
                            return false;
                        }
                        if !editor.focus_handle.is_focused(window) {
                            editor.cursor_visible = true;
                            return false;
                        }
                        editor.cursor_visible = !editor.cursor_visible;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Expands folds hiding buffer `row` and centres it when it is outside the viewport.
    #[allow(
        clippy::cast_precision_loss,
        reason = "line indices fit cleanly within f32 mantissa"
    )]
    fn reveal_row(&mut self, row: usize) {
        self.fold_map.reveal_line(row);
        let total_lines = self.visual_line_count();
        let lh = self.last_viewport.line_height.max(1.0);
        let vh = self.last_viewport.viewport_height.max(lh);
        let top = self.fold_map.visual_row_of(row) as f32 * lh;
        if top < self.scroll_offset.y || top + lh > self.scroll_offset.y + vh {
            self.scroll_offset.y = self
                .last_viewport
                .clamp_scroll_y(top - (vh - lh) / 2.0, total_lines);
        }
    }

    /// Scrolls by the minimal delta that keeps the primary cursor inside the viewport
    /// with a 2-line vertical and 4-character horizontal margin.
    #[allow(
        clippy::cast_precision_loss,
        reason = "line indices fit cleanly within f32 mantissa"
    )]
    fn ensure_primary_cursor_visible(&mut self) {
        let total_lines = self.visual_line_count();
        let (row, col) = self.state.primary_point();
        let visual_row = self.fold_map.visual_row_of(row);

        let lh = self.last_viewport.line_height.max(1.0);
        let vh = self.last_viewport.viewport_height.max(lh);
        let margin_y = (lh * 2.0).min(vh * 0.4);
        let cursor_top = visual_row as f32 * lh;
        let cursor_bottom = cursor_top + lh;

        if cursor_top < self.scroll_offset.y + margin_y {
            self.scroll_offset.y = self
                .last_viewport
                .clamp_scroll_y(cursor_top - margin_y, total_lines);
        } else if cursor_bottom > self.scroll_offset.y + vh - margin_y {
            self.scroll_offset.y = self
                .last_viewport
                .clamp_scroll_y(cursor_bottom + margin_y - vh, total_lines);
        }

        let char_advance = self.last_viewport.char_advance.max(1.0);
        let vw = self.last_viewport.viewport_width.max(char_advance);
        let margin_x = (char_advance * 4.0).min(vw * 0.25);
        // Content-space x of the caret (independent of the current horizontal scroll).
        let cursor_x =
            self.x_for_row_col(row, col) - self.last_gutter_width_px + self.scroll_offset.x;
        // Allow scrolling past the last measured line width while typing at the line end.
        let max_x = self.max_scroll_x.max(cursor_x + margin_x - vw);
        if cursor_x < self.scroll_offset.x + margin_x {
            self.scroll_offset.x = (cursor_x - margin_x).clamp(0.0, max_x.max(0.0));
        } else if cursor_x > self.scroll_offset.x + vw - margin_x {
            self.scroll_offset.x = (cursor_x + margin_x - vw).clamp(0.0, max_x.max(0.0));
        }
    }

    /// Maps a window position to `(row, byte_offset, in_gutter)`.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped non-negative viewport coordinates fit cleanly in usize"
    )]
    fn hit_test_point(&self, pos: Point<Pixels>) -> (usize, usize, bool) {
        let snap = self.state.snapshot();
        let total_lines = snap.len_lines().max(1);
        let local_x = f32::from(pos.x) - f32::from(self.last_canvas_bounds.origin.x);
        let local_y = f32::from(pos.y) - f32::from(self.last_canvas_bounds.origin.y);
        let lh = self.last_viewport.line_height.max(1.0);
        let visual_row = (((local_y + self.scroll_offset.y).max(0.0) / lh).floor() as usize)
            .min(self.visual_line_count().saturating_sub(1));
        let row = self
            .fold_map
            .visual_to_buffer_line(visual_row)
            .min(total_lines.saturating_sub(1));
        let in_gutter = local_x < self.last_gutter_width_px;

        let line_start = snap.rope().line_to_byte(row);
        let line_len = snap.line_len_bytes(row).unwrap_or(0);
        let content_x = local_x - self.last_gutter_width_px + self.scroll_offset.x;
        let byte = if in_gutter {
            line_start
        } else if let Some(line) = self.visible_shaped_lines.iter().find(|l| l.row == row) {
            let rel_idx = line
                .shaped
                .closest_index_for_x(px((content_x - line.x_offset).max(0.0)));
            (line_start + line.byte_start + rel_idx).min(line_start + line_len)
        } else {
            let approx_chars =
                (content_x.max(0.0) / self.last_viewport.char_advance.max(1.0)).round() as usize;
            let line_start_char = snap.byte_to_char(line_start).unwrap_or(0);
            let line_chars = snap
                .slice_bytes(line_start..line_start + line_len)
                .map_or(0, |s| s.len_chars());
            snap.char_to_byte(line_start_char + approx_chars.min(line_chars))
                .unwrap_or(line_start)
        };
        (row, byte, in_gutter)
    }

    /// Inserts `text` at all active selections/carets and emits `EditorEvent::Edited`.
    pub fn insert_text_at_caret(
        &mut self,
        text: &str,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.run_edit(window, cx, |state, _| state.insert_text(text));
    }

    /// Replaces the byte range `range` with `text` and emits `EditorEvent::Edited`.
    pub fn replace_byte_range(
        &mut self,
        range: Range<usize>,
        text: &str,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.run_edit(window, cx, |state, _| state.replace_byte_span(range, text));
    }

    /// Finishes an input dispatch: auto-scroll (if the caret moved), latency sample, repaint.
    fn finish_input(
        &mut self,
        started: Instant,
        scroll_to_cursor: bool,
        cx: &mut Context<'_, Self>,
    ) {
        self.reveal_cursors();
        if scroll_to_cursor {
            self.ensure_primary_cursor_visible();
        }
        self.input_latency.record(started.elapsed());
        self.emit_if_edited(cx);
        self.emit_if_cursor_moved(cx);
        cx.notify();
    }

    /// Emits [`EditorEvent::CursorMoved`] whenever `primary_head()` changes through this view.
    fn emit_if_cursor_moved(&mut self, cx: &mut Context<'_, Self>) {
        let head = self.state.primary_head();
        if head != self.last_emitted_head {
            self.last_emitted_head = head;
            cx.emit(EditorEvent::CursorMoved);
        }
    }

    /// Emits [`EditorEvent::Edited`] once per document version change made through this view,
    /// so sibling splits sharing the buffer (and the tab dirty badge) refresh immediately.
    fn emit_if_edited(&mut self, cx: &mut Context<'_, Self>) {
        let version = self.state.snapshot().version();
        if version != self.last_emitted_version {
            self.last_emitted_version = version;
            if self.find_bar.is_open() {
                let snap = self.state.snapshot();
                self.find_bar.recompute(&snap, self.state.primary_head());
            }
            if self.language_hint == SourceLanguageKind::Sql {
                self.refresh_sql_entry_points();
            }
            self.schedule_git_diff(cx);
            cx.emit(EditorEvent::Edited);
        }
    }

    fn run_edit(
        &mut self,
        window: &Window,
        cx: &mut Context<'_, Self>,
        edit: impl FnOnce(&mut EditorState, &mut App) -> bool,
    ) {
        let started = Instant::now();
        self.reset_cursor_blink(window, cx);
        self.state.sync_external_edits();
        let lines_before = self.state.snapshot().len_lines();
        let row_before = self.state.primary_point().0;
        let changed = edit(&mut self.state, cx);
        let lines_after = self.state.snapshot().len_lines();
        if lines_after != lines_before {
            let delta = isize::try_from(lines_after)
                .unwrap_or(isize::MAX)
                .saturating_sub(isize::try_from(lines_before).unwrap_or(isize::MAX));
            self.fold_map.shift_after_edit(row_before, delta);
        }
        self.finish_input(started, changed, cx);
    }

    /// Returns `true` when `byte` points to a navigable identifier (`Go to Definition`).
    #[must_use]
    pub fn can_go_to_definition_at(&self, byte: usize) -> bool {
        self.language_hint != SourceLanguageKind::Unknown
            && navigable_identifier_at_byte(&self.state.snapshot(), byte, self.language_hint)
                .is_some()
    }

    /// Copies the current selection (or active line) to the system clipboard.
    pub fn copy_selection(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(text) = self.state.copy() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// Cuts the current selection (or active line) to the system clipboard.
    pub fn cut_selection(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, cx| {
            state.cut().is_some_and(|text| {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                true
            })
        });
    }

    /// Pastes plain text from the system clipboard at the active cursor(s).
    pub fn paste_from_clipboard(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, cx| {
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .is_some_and(|text| state.paste(&text))
        });
    }

    fn copy_action(&mut self, _: &actions::Copy, _window: &mut Window, cx: &mut Context<'_, Self>) {
        self.copy_selection(cx);
    }

    fn cut_action(&mut self, _: &actions::Cut, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.cut_selection(window, cx);
    }

    fn paste_action(
        &mut self,
        _: &actions::Paste,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.paste_from_clipboard(window, cx);
    }

    fn select_all_action(
        &mut self,
        _: &actions::SelectAll,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.run_edit(window, cx, |state, _| {
            state.select_all();
            false
        });
    }

    fn undo_action(&mut self, _: &actions::Undo, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.undo());
    }

    fn redo_action(&mut self, _: &actions::Redo, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.run_edit(window, cx, |state, _| state.redo());
    }

    fn escape_action(
        &mut self,
        _: &actions::Escape,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.run_edit(window, cx, |state, _| {
            state.escape();
            false
        });
    }

    fn motion(
        &mut self,
        motion: Motion,
        extend: bool,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.run_edit(window, cx, |state, _| {
            state.move_selections(motion, extend);
            true
        });
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "visible line count is a small non-negative value"
    )]
    fn page_lines(&self) -> usize {
        ((self.last_viewport.viewport_height / self.last_viewport.line_height.max(1.0)).floor()
            as usize)
            .saturating_sub(1)
            .max(1)
    }

    /// Handles navigation and editing keys via [`map_editor_key`]. Printable characters are
    /// left to `EntityInputHandler`; clipboard, Select All and Undo/Redo go through actions.
    /// Propagation is stopped only for consumed keys, so the IME never inserts twice.
    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let m = event.keystroke.modifiers;
        let macos = cfg!(target_os = "macos");
        let mods = KeyMods {
            primary: if macos { m.platform } else { m.control },
            alt: m.alt,
            shift: m.shift,
            secondary: if macos { m.control } else { m.platform },
        };
        let Some(command) = map_editor_key(event.keystroke.key.as_str(), mods, macos) else {
            return;
        };
        if self.state.is_read_only()
            && matches!(
                command,
                EditorKeyCommand::Newline
                    | EditorKeyCommand::Tab
                    | EditorKeyCommand::DeleteBackward
                    | EditorKeyCommand::DeleteForward
            )
        {
            cx.stop_propagation();
            return;
        }
        match command {
            EditorKeyCommand::Escape => self.run_edit(window, cx, |state, _| {
                state.escape();
                false
            }),
            EditorKeyCommand::Newline => {
                self.run_edit(window, cx, |state, _| state.insert_text("\n"));
            }
            EditorKeyCommand::Tab => {
                self.run_edit(window, cx, |state, _| state.insert_text(TAB_INSERT));
            }
            EditorKeyCommand::DeleteBackward => {
                self.run_edit(window, cx, |state, _| state.delete_backward());
            }
            EditorKeyCommand::DeleteForward => {
                self.run_edit(window, cx, |state, _| state.delete_forward());
            }
            EditorKeyCommand::Move { motion, extend } => self.motion(motion, extend, window, cx),
            EditorKeyCommand::Page { down, extend } => self.page(down, extend, window, cx),
        }
        cx.stop_propagation();
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "page line count fits cleanly within f32"
    )]
    fn page(&mut self, down: bool, extend: bool, window: &Window, cx: &mut Context<'_, Self>) {
        let lines = self.page_lines();
        let delta = lines as f32 * self.last_viewport.line_height;
        let total_lines = self.visual_line_count();
        self.scroll_offset.y = self.last_viewport.clamp_scroll_y(
            self.scroll_offset.y + if down { delta } else { -delta },
            total_lines,
        );
        self.run_edit(window, cx, |state, _| {
            state.move_vertical_page(lines, down, extend);
            true
        });
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let started = Instant::now();
        self.cancel_hover_doc_timer();
        cx.emit(EditorEvent::HoverDismissRequested);
        window.focus(&self.focus_handle);
        self.reset_cursor_blink(window, cx);
        self.state.sync_external_edits();
        cx.emit(EditorEvent::Focused);

        let local_x = f32::from(event.position.x) - f32::from(self.last_canvas_bounds.origin.x);
        let total_lines = self.visual_line_count();
        if self
            .last_viewport
            .vertical_scrollbar_thumb(self.scroll_offset.y, total_lines)
            .is_some()
            && self.is_in_scrollbar_hit_zone(local_x)
        {
            self.scrollbar_drag = Some(ScrollbarDrag {
                start_mouse_y: f32::from(event.position.y),
                start_scroll_y: self.scroll_offset.y,
            });
            self.finish_input(started, false, cx);
            return;
        }

        let (row, byte, in_gutter) = self.hit_test_point(event.position);
        let mods = event.modifiers;
        let macos = cfg!(target_os = "macos");
        let go_to_def_click =
            event.click_count == 1 && !in_gutter && is_go_to_def_modifiers(mods, macos);
        if self.handle_fold_or_run_click(event, row, local_x, in_gutter, cx) {
            cx.stop_propagation();
            self.finish_input(started, false, cx);
            return;
        }
        if in_gutter {
            let anchor_row = if mods.shift {
                self.state.primary_point().0
            } else {
                row
            };
            self.state.select_lines(anchor_row, row);
            self.drag_mode = DragMode::Lines { anchor_row };
        } else if event.click_count >= 3 {
            self.state.select_lines(row, row);
        } else if event.click_count == 2 {
            self.state.select_word_at(byte);
        } else if go_to_def_click {
            self.drag_mode = DragMode::None;
            self.hover_link.link = None;
            self.state.set_caret(byte);
            if navigable_identifier_at_byte(&self.state.snapshot(), byte, self.language_hint)
                .is_some()
            {
                cx.emit(EditorEvent::GoToDefinition { row, byte });
            }
        } else if mods.alt {
            self.state.add_cursor_at(byte);
        } else if mods.shift {
            self.state.extend_primary_to(byte);
            self.drag_mode = DragMode::Text;
        } else {
            self.state.set_caret(byte);
            self.drag_mode = DragMode::Text;
        }
        cx.stop_propagation();
        self.finish_input(started, false, cx);
    }

    fn handle_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.cancel_hover_doc_timer();
        cx.emit(EditorEvent::HoverDismissRequested);
        window.focus(&self.focus_handle);
        self.reset_cursor_blink(window, cx);
        self.state.sync_external_edits();
        cx.emit(EditorEvent::Focused);

        let (row, byte, in_gutter) = self.hit_test_point(event.position);
        if !in_gutter {
            let inside_selection = self.state.selections().as_slice().iter().any(|sel| {
                let range = sel.range();
                !range.is_empty() && byte >= range.start && byte <= range.end
            });
            if !inside_selection {
                self.state.set_caret(byte);
            }
        }
        self.emit_if_cursor_moved(cx);
        cx.emit(EditorEvent::ContextMenuRequested {
            position: event.position,
            row,
            byte,
            in_gutter,
        });
        cx.stop_propagation();
        cx.notify();
    }

    /// Handles single clicks on the gutter `▶` / fold chevron slots and on `... (N lines)`
    /// pills. Returns `true` when the click was consumed.
    fn handle_fold_or_run_click(
        &mut self,
        event: &MouseDownEvent,
        row: usize,
        local_x: f32,
        in_gutter: bool,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let macos = cfg!(target_os = "macos");
        let primary_held = if macos {
            event.modifiers.platform
        } else {
            event.modifiers.control
        };
        if event.click_count != 1 || event.modifiers.shift || event.modifiers.alt || primary_held {
            return false;
        }
        if !in_gutter {
            let Some(line) = self
                .fold_pills
                .iter()
                .find(|(bounds, _)| bounds.contains(&event.position))
                .map(|(_, line)| *line)
            else {
                return false;
            };
            return self.fold_map.expand_at(line);
        }
        match ViewportMetrics::gutter_slot_at(local_x, self.last_gutter_width_px) {
            GutterSlot::Run => {
                if let Some(entry) = self.entry_point_at(row).cloned() {
                    cx.emit(EditorEvent::RunEntryPoint(Box::new(entry)));
                    return true;
                }
                if let Some(diag) = self.quick_fix_row(row).cloned() {
                    let byte = diag.byte_range.start;
                    self.state.set_caret(byte);
                    cx.emit(EditorEvent::QuickFixRequested { row, byte });
                    cx.notify();
                    return true;
                }
                false
            }
            GutterSlot::Fold => self.toggle_fold_row(row),
            GutterSlot::Other => {
                // IntelliJ New UI: a click on the line number toggles a breakpoint.
                cx.emit(EditorEvent::ToggleBreakpoint(row));
                true
            }
        }
    }

    /// Handles hover over the scrollbar zone, `Cmd+Hover` link highlighting, and Quick Doc
    /// 300 ms hover debounce (only while the pointer is over the editor).
    fn handle_hover_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.scrollbar_drag.is_some() || self.is_selecting() {
            if self.hover_doc_ident.take().is_some() {
                self.hover_doc_epoch = self.hover_doc_epoch.wrapping_add(1);
                cx.emit(EditorEvent::HoverPointerLeft);
            }
            if self.hover_link.link.take().is_some() {
                cx.notify();
            }
            return;
        }
        let local_x = f32::from(event.position.x) - f32::from(self.last_canvas_bounds.origin.x);
        let hovered = self.is_in_scrollbar_hit_zone(local_x)
            && self.last_viewport.max_scroll_y(self.visual_line_count()) > 0.0;
        let scrollbar_changed = hovered != self.scrollbar_hovered;
        if scrollbar_changed {
            self.scrollbar_hovered = hovered;
        }

        self.hover_link.last_position = Some(event.position);
        self.hover_link.modifier_held =
            is_go_to_def_modifiers(event.modifiers, cfg!(target_os = "macos"));
        let link_changed = self.recompute_hovered_link();

        if self.hover_link.modifier_held {
            if self.hover_doc_ident.take().is_some() {
                self.hover_doc_epoch = self.hover_doc_epoch.wrapping_add(1);
                cx.emit(EditorEvent::HoverPointerLeft);
            }
        } else if let Some((byte, range)) = self
            .ident_at_window_point(event.position)
            .or_else(|| self.diagnostic_hover_target_at_window_point(event.position))
        {
            if self.hover_doc_ident.as_ref() != Some(&range) {
                if self.hover_doc_ident.is_some() {
                    cx.emit(EditorEvent::HoverPointerLeft);
                }
                self.hover_doc_ident = Some(range.clone());
                self.hover_doc_epoch = self.hover_doc_epoch.wrapping_add(1);
                let epoch = self.hover_doc_epoch;
                let delay = Duration::from_millis(hover_doc::HOVER_DOC_DELAY_MS);
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    this.update(cx, |editor, cx| {
                        if editor.hover_doc_epoch == epoch
                            && !editor.hover_link.modifier_held
                            && !editor.is_selecting()
                            && editor.scrollbar_drag.is_none()
                            && editor.hover_doc_ident.as_ref() == Some(&range)
                        {
                            cx.emit(EditorEvent::HoverDocRequested {
                                byte,
                                ident_range: range,
                            });
                        }
                    })
                    .ok();
                })
                .detach();
            }
        } else if self.hover_doc_ident.take().is_some() {
            self.hover_doc_epoch = self.hover_doc_epoch.wrapping_add(1);
            cx.emit(EditorEvent::HoverPointerLeft);
        }

        if scrollbar_changed || link_changed {
            cx.notify();
        }
    }

    const fn is_selecting(&self) -> bool {
        !matches!(self.drag_mode, DragMode::None)
    }

    /// Window-level drag handler (registered in paint), so dragging keeps working and
    /// auto-scrolls when the pointer leaves the editor bounds.
    pub(crate) fn handle_drag_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(drag) = self.scrollbar_drag {
            let total_lines = self.visual_line_count();
            if let Some((_thumb_y, thumb_height)) = self
                .last_viewport
                .vertical_scrollbar_thumb(self.scroll_offset.y, total_lines)
            {
                let track_span = (self.last_viewport.viewport_height - thumb_height).max(1.0);
                let max_scroll = self.last_viewport.max_scroll_y(total_lines);
                let dy = f32::from(event.position.y) - drag.start_mouse_y;
                let scroll_delta = (dy / track_span) * max_scroll;
                self.scroll_offset.y = self
                    .last_viewport
                    .clamp_scroll_y(drag.start_scroll_y + scroll_delta, total_lines);
                cx.emit(EditorEvent::Scrolled);
                cx.notify();
            }
            return;
        }
        if !self.is_selecting() || !event.dragging() {
            if !self.last_canvas_bounds.contains(&event.position) {
                self.hover_link.last_position = None;
                if self.hover_doc_ident.take().is_some() {
                    self.hover_doc_epoch = self.hover_doc_epoch.wrapping_add(1);
                    cx.emit(EditorEvent::HoverPointerLeft);
                }
                if self.hover_link.link.take().is_some() {
                    cx.notify();
                }
            }
            return;
        }
        self.last_drag_position = Some(event.position);
        self.extend_drag_selection(event.position);
        cx.notify();
        if self.autoscroll_delta(event.position) != 0.0 && !self.autoscroll_running {
            self.start_drag_autoscroll(window, cx);
        }
    }

    fn extend_drag_selection(&mut self, position: Point<Pixels>) {
        let (row, byte, _) = self.hit_test_point(position);
        if let DragMode::Lines { anchor_row } = self.drag_mode {
            self.state.select_lines(anchor_row, row);
        } else {
            self.state.extend_primary_to(byte);
        }
    }

    /// Returns the per-tick vertical auto-scroll delta for a drag at `position`
    /// (`0.0` while the pointer is inside the viewport).
    fn autoscroll_delta(&self, position: Point<Pixels>) -> f32 {
        let top = f32::from(self.last_canvas_bounds.origin.y);
        let bottom = top + self.last_viewport.viewport_height;
        let y = f32::from(position.y);
        let lh = self.last_viewport.line_height;
        if y < top {
            -(lh * (1.0 + (top - y) / lh).min(AUTOSCROLL_MAX_LINES_PER_TICK))
        } else if y > bottom {
            lh * (1.0 + (y - bottom) / lh).min(AUTOSCROLL_MAX_LINES_PER_TICK)
        } else {
            0.0
        }
    }

    /// Smoothly scrolls every frame tick while a drag selection is held outside the viewport.
    fn start_drag_autoscroll(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.autoscroll_running = true;
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(AUTOSCROLL_TICK).await;
                let keep_going = this
                    .update(cx, |editor, cx| {
                        let Some(pos) = editor.last_drag_position else {
                            editor.autoscroll_running = false;
                            return false;
                        };
                        let delta = editor.autoscroll_delta(pos);
                        if !editor.is_selecting() || delta == 0.0 {
                            editor.autoscroll_running = false;
                            return false;
                        }
                        let total_lines = editor.visual_line_count();
                        editor.scroll_offset.y = editor
                            .last_viewport
                            .clamp_scroll_y(editor.scroll_offset.y + delta, total_lines);
                        editor.extend_drag_selection(pos);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Window-level mouse-up handler (registered in paint): ends drags even outside the editor.
    pub(crate) fn handle_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let changed = self.scrollbar_drag.take().is_some() || self.is_selecting();
        self.drag_mode = DragMode::None;
        self.last_drag_position = None;
        if changed {
            cx.notify();
        }
    }
}

impl EventEmitter<EditorEvent> for EditorView {}

impl Render for EditorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        if self.resolved_font_family.is_none() {
            self.resolved_font_family = Some(
                crate::terminal::terminal_view::resolve_installed_monospace_font(
                    self.font_family.as_ref(),
                    window,
                ),
            );
        }
        // A sibling split may have edited the shared document since the last frame.
        if self.state.sync_external_edits() {
            let snap = self.state.snapshot();
            self.last_emitted_version = snap.version();
            if self.find_bar.is_open() {
                self.find_bar.recompute(&snap, self.state.primary_head());
            }
            if self.language_hint == SourceLanguageKind::Sql {
                self.refresh_sql_entry_points();
            }
            self.schedule_git_diff(cx);
        }
        let mut container = div()
            .size_full()
            .relative()
            .key_context(actions::EDITOR_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_action(cx.listener(Self::copy_action))
            .on_action(cx.listener(Self::cut_action))
            .on_action(cx.listener(Self::paste_action))
            .on_action(cx.listener(Self::select_all_action))
            .on_action(cx.listener(Self::undo_action))
            .on_action(cx.listener(Self::redo_action))
            .on_action(cx.listener(Self::escape_action))
            .on_action(cx.listener(Self::fold_at_cursor_action))
            .on_action(cx.listener(Self::unfold_at_cursor_action))
            .on_action(cx.listener(Self::toggle_fold_action))
            .on_action(cx.listener(Self::fold_all_action))
            .on_action(cx.listener(Self::unfold_all_action))
            .on_action(cx.listener(Self::run_entry_point_action))
            .on_action(cx.listener(|this, _: &actions::MoveLeft, window, cx| {
                this.motion(Motion::Left, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &actions::MoveRight, window, cx| {
                this.motion(Motion::Right, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &actions::MoveUp, window, cx| {
                this.motion(Motion::Up, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &actions::MoveDown, window, cx| {
                this.motion(Motion::Down, false, window, cx);
            }))
            .on_scroll_wheel(cx.listener(Self::handle_scroll_wheel))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(Self::handle_right_mouse_down),
            )
            .on_mouse_move(cx.listener(Self::handle_hover_move))
            .child(EditorCanvasElement::new(cx.entity()));
        if self.find_bar.is_open() {
            container = container.child(render_find_bar(
                &self.find_bar,
                &self.find_focus_handle,
                self.state.is_read_only(),
                cx.global::<crate::theme::KovaTheme>(),
                cx,
            ));
        }
        container
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use kova_buffer::Buffer;

    use crate::editor::line_cache::{LineCacheKey, ShapedLineCache};
    use crate::editor::viewport::ViewportMetrics;

    #[test]
    fn virtualizes_one_million_line_snapshot_in_o_viewport() {
        let mut big = String::with_capacity(22 * 1_000_000);
        for i in 0..1_000_000usize {
            let _ = writeln!(big, "line {i:07} content");
        }
        let buffer = Buffer::from_text(&big);
        drop(big);

        let snapshot = buffer.snapshot();
        assert_eq!(snapshot.len_lines(), 1_000_001);

        let metrics = ViewportMetrics::new(19.0, 7.8, 1200.0, 800.0);
        let scroll_y = 500_000.0 * 19.0;
        let visible = metrics.visible_line_range(scroll_y, snapshot.len_lines());
        assert!(visible.len() <= 60);

        let mut scratch = String::with_capacity(128);
        let mut cache = ShapedLineCache::new(512);
        cache.sync_context(snapshot.version().as_u64(), 0, 0, 0, 13.0);

        for row in visible.clone() {
            scratch.clear();
            let slice = snapshot.line_slice(row).expect("visible row in bounds");
            for chunk in slice.chunks() {
                scratch.push_str(chunk);
            }
            let (range, _) = ViewportMetrics::visible_utf8_window(&scratch, 0.0, 7.8, 1200.0);
            cache.insert(
                LineCacheKey::new(row, range.start, range.end),
                scratch.len(),
            );
        }

        assert_eq!(cache.len(), visible.len());
        assert!(cache.len() <= 512);
    }

    #[test]
    fn go_to_def_modifiers_never_collide_with_alt_multicursor_or_shift() {
        use super::is_go_to_def_modifiers;
        let cmd = gpui::Modifiers::command();
        let ctrl = gpui::Modifiers::control();
        let alt = gpui::Modifiers::alt();
        let shift = gpui::Modifiers::shift();

        // macOS: Cmd only.
        assert!(is_go_to_def_modifiers(cmd, true));
        assert!(!is_go_to_def_modifiers(ctrl, true));
        assert!(!is_go_to_def_modifiers(cmd | alt, true));
        assert!(!is_go_to_def_modifiers(cmd | shift, true));
        assert!(!is_go_to_def_modifiers(alt, true));

        // Linux: Ctrl only.
        assert!(is_go_to_def_modifiers(ctrl, false));
        assert!(!is_go_to_def_modifiers(cmd, false));
        assert!(!is_go_to_def_modifiers(ctrl | alt, false));
        assert!(!is_go_to_def_modifiers(ctrl | shift, false));
        assert!(!is_go_to_def_modifiers(alt, false));
    }
}
