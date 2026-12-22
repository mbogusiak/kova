//! Single-row 44px project worktree top bar, item menu, and `+ Task` modal (`KOVA-097`).
//!
//! Layout invariants:
//! - Always renders as a single horizontal row of fixed height [`WORKTREE_BAR_HEIGHT_PX`] (`44.0px`)
//!   with `flex_nowrap` — never wraps onto a second row.
//! - `main BASE` is always at index `0`, always visible, default active, and non-removable.
//! - Snapshots from a different `ProjectId` than the active window project are rejected to prevent
//!   cross-project data mixing during rapid switches.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement as _, IntoElement as _, Keystroke,
    MouseButton, MouseDownEvent, ParentElement as _, Stateful, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use kova_config::{
    ChildProcessEnvironment, KovaPaths, contains_url_credentials, is_secret_key_name,
    redact_sensitive_text,
};
use kova_core::project::BuildSystemKind;
use kova_core::{ProjectId, WorktreeId};
use kova_theme::{RgbaColor, StatusState, StatusTokens, WorktreeSlot, WorktreeTokens};

use super::finish_menu::FinishActionKind;
use super::project_sidebar::render_sidebar_stack_icon;
use super::{Palette, TITLEBAR_LEFT_PADDING_PX, WorkspaceShell};
use crate::app_menu::CommandPalette;
use crate::dock::focus::WORKTREE_BAR_HEIGHT_PX;
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Estimated minimum width of one worktree pill used for single-row overflow calculation.
const ESTIMATED_ITEM_WIDTH_PX: f32 = 168.0;
/// Reserved width on the right side of the top bar (`+ Task`, `Blocked`, `Finish`).
const RIGHT_CONTROLS_RESERVED_WIDTH_PX: f32 = 280.0;

/// Stable non-alarming color slot for a worktree identity line (`KOVA-095`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorktreeAccentSlot {
    /// Primary `main BASE` checkout (`#64748B`).
    Main,
    /// First linked worktree slot (`#6366F1`).
    Wt1,
    /// Second linked worktree slot (`#14B8A6`).
    Wt2,
    /// Third linked worktree slot (`#8B5CF6`).
    Wt3,
    /// Fourth linked worktree slot (`#0EA5E9`).
    Wt4,
}

impl WorktreeAccentSlot {
    /// Converts this UI accent slot to the `kova_theme` [`WorktreeSlot`].
    #[must_use]
    pub const fn to_theme_slot(self) -> WorktreeSlot {
        match self {
            Self::Main => WorktreeSlot::Main,
            Self::Wt1 => WorktreeSlot::Wt1,
            Self::Wt2 => WorktreeSlot::Wt2,
            Self::Wt3 => WorktreeSlot::Wt3,
            Self::Wt4 => WorktreeSlot::Wt4,
        }
    }

    /// Resolves this slot to its stable cool [`RgbaColor`] from [`WorktreeTokens`].
    #[must_use]
    pub const fn color(self, tokens: &WorktreeTokens) -> RgbaColor {
        tokens.indicator(self.to_theme_slot()).color
    }

    /// Deterministically assigns a linked worktree slot (`Wt1..=Wt4`) for 0-based linked index.
    #[must_use]
    pub const fn for_linked_index(linked_index: usize) -> Self {
        match linked_index % 4 {
            0 => Self::Wt1,
            1 => Self::Wt2,
            2 => Self::Wt3,
            _ => Self::Wt4,
        }
    }
}

/// Agent / session status displayed on a worktree top-bar item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WorktreeAgentStatus {
    /// No active agent work; idle.
    #[default]
    Idle,
    /// Agent is actively working (`#3B82F6`).
    Working,
    /// Agent is blocked waiting for human review (`#E5A00D`).
    Blocked,
    /// Agent finished and is ready (`#3FB950`).
    Ready,
    /// Agent or worktree reported an error (`#E05252`).
    Error,
    /// Herdr core or provider is unavailable.
    Unavailable,
}

impl WorktreeAgentStatus {
    /// Compact single-character status glyph shown in the worktree pill.
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Idle => "○",
            Self::Working => "●",
            Self::Blocked => "▲",
            Self::Ready => "✓",
            Self::Error => "✕",
            Self::Unavailable => "◌",
        }
    }

    /// Human-readable status label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Working => "Working",
            Self::Blocked => "Blocked",
            Self::Ready => "Ready",
            Self::Error => "Error",
            Self::Unavailable => "Unavailable",
        }
    }

    /// Resolves this status to its semantic [`RgbaColor`] using `KOVA-095` [`StatusTokens`].
    #[must_use]
    pub const fn color(self, status: &StatusTokens, muted: RgbaColor) -> RgbaColor {
        match self {
            Self::Blocked => status.color_for(StatusState::Blocked),
            Self::Error => status.color_for(StatusState::Error),
            Self::Ready => status.color_for(StatusState::Ready),
            Self::Working => status.color_for(StatusState::Working),
            Self::Idle | Self::Unavailable => muted,
        }
    }
}

/// One worktree entry displayed in the single-row top bar.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "flat snapshot DTO mirroring independent Git and agent flags"
)]
pub struct WorktreeBarItem {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Stable worktree identity.
    pub worktree_id: WorktreeId,
    /// Whether this item is the primary `main BASE` checkout (always index `0`, non-removable).
    pub is_main_base: bool,
    /// Stable 2px accent line slot.
    pub accent: WorktreeAccentSlot,
    /// Checked-out branch or detached head label.
    pub branch: String,
    /// Compact agent/provider glyph shown before the status glyph.
    pub agent_glyph: &'static str,
    /// Current agent lifecycle status.
    pub status: WorktreeAgentStatus,
    /// Number of modified/untracked files in this worktree.
    pub changed_count: usize,
    /// Whether the worktree has uncommitted or untracked changes.
    pub is_dirty: bool,
    /// Whether the Git worktree is locked.
    pub is_locked: bool,
    /// Whether an agent session is currently running/working in this worktree.
    pub has_running_agent: bool,
    /// Optional physical root path (used by `Copy Path` in the item menu).
    pub root_path: Option<PathBuf>,
    /// Redacted preview of dirty file paths for `KOVA-093` confirmation dialogs.
    pub dirty_preview: Vec<String>,
}

/// Per-project snapshot delivered from `kova_app` to [`WorktreeTopBarModel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeBarSnapshot {
    /// Owning project identity (must match the shell's active project).
    pub project_id: ProjectId,
    /// Currently active worktree identity for this project.
    pub active_worktree_id: WorktreeId,
    /// Worktree entries (`main BASE` is normalized to index `0`).
    pub items: Vec<WorktreeBarItem>,
}

/// Single-row geometry metrics computed by [`WorktreeTopBarModel::layout_metrics`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorktreeBarLayoutMetrics {
    /// Fixed height of the worktree top bar (`44.0px`).
    pub height_px: f32,
    /// Number of rendered rows (always `1`).
    pub row_count: usize,
    /// Total number of worktree items in the row.
    pub item_count: usize,
    /// Whether horizontal scrolling/clipping is active to preserve the single-row invariant.
    pub horizontal_overflow: bool,
}

/// Context-menu action for a single worktree item in the top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeItemMenuAction {
    /// Switch active worktree to this item.
    Switch,
    /// Open or focus the worktree's terminal/agent session.
    OpenTerminalAgent,
    /// Copy the worktree root path to the clipboard.
    CopyPath,
    /// Open the `Finish` menu for this worktree.
    Finish,
    /// Remove this linked worktree (disabled on `main BASE` and locked worktrees).
    Remove,
}

impl WorktreeItemMenuAction {
    /// Human-readable label shown in the item context menu.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Switch => "Switch to Worktree",
            Self::OpenTerminalAgent => "Open Terminal / Agent",
            Self::CopyPath => "Copy Path",
            Self::Finish => "Finish…",
            Self::Remove => "Remove Worktree…",
        }
    }
}

/// Commands emitted by the worktree top bar, blocked queue, and finish menu to `kova_app`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeHostCommand {
    /// Switch the active worktree for `project_id`.
    SelectWorktree {
        /// Owning project identity.
        project_id: ProjectId,
        /// Target worktree identity.
        worktree_id: WorktreeId,
    },
    /// Create a new linked task worktree (`+ Task` / `⌘N`).
    CreateTaskWorktree {
        /// Owning project identity.
        project_id: ProjectId,
        /// New branch short name.
        branch: String,
        /// Optional base ref (defaults to `HEAD` / `main`).
        base: Option<String>,
        /// Optional agent provider label (`"claude"`, `"codex"`, `"gemini"`, or custom).
        agent_provider: Option<String>,
        /// Explicit external symlink root directories allowlisted before start (`KOVA-114`).
        symlink_allowlist: Vec<PathBuf>,
        /// Explicit non-secret environment overrides (`KEY=VALUE`) for child processes (`KOVA-114`).
        env_overrides: BTreeMap<String, String>,
        /// Optional explicit port offset (`1..=9999`) for the worktree (`KOVA-114`).
        port_offset: Option<u16>,
        /// Optional base TCP port (`>= 1024`) to validate with `port_offset` before start (`KOVA-114`).
        base_port: Option<u16>,
    },
    /// Focus or open the terminal/agent pane for a worktree.
    OpenWorktreeTerminal {
        /// Owning project identity.
        project_id: ProjectId,
        /// Target worktree identity.
        worktree_id: WorktreeId,
    },
    /// Activate a blocked agent cross-project (`⌘J` queue). Never sends automatic `Y/N`.
    ActivateBlockedTarget {
        /// Target project identity.
        project_id: ProjectId,
        /// Target worktree identity.
        worktree_id: WorktreeId,
        /// Target Herdr session identifier.
        session_id: String,
    },
    /// Execute a `Finish` action (PR, Local Merge, or Cleanup) under `KOVA-093` confirmation rules.
    ExecuteFinish {
        /// Owning project identity.
        project_id: ProjectId,
        /// Target worktree identity.
        worktree_id: WorktreeId,
        /// Selected finish operation.
        kind: FinishActionKind,
        /// `true` only after explicit user confirmation of dirty/destructive state.
        confirm_dirty: bool,
    },
    /// Close and clean all linked Git worktrees of a project off the UI thread (protecting `main BASE`).
    CleanAllWorktrees {
        /// Owning project root path.
        project_root: PathBuf,
    },
}

/// Host callback receiving [`WorktreeHostCommand`] actions from [`WorkspaceShell`].
pub type WorktreeHostSink = Arc<dyn Fn(WorktreeHostCommand) + Send + Sync>;

/// Result of a finish operation reported back from `kova_app`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishOperationResult {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Target worktree identity.
    pub worktree_id: WorktreeId,
    /// Executed finish action kind.
    pub kind: FinishActionKind,
    /// Whether the operation succeeded.
    pub succeeded: bool,
    /// Redacted status or error message for UI display.
    pub message: String,
}

/// Headless model for the single-row 44px project worktree top bar.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeTopBarModel {
    current_project_id: Option<ProjectId>,
    active_worktree_id: Option<WorktreeId>,
    items: Vec<WorktreeBarItem>,
    open_item_menu: Option<WorktreeId>,
    open_item_menu_x: Option<i32>,
    overflow_menu_open: bool,
    last_finish_banner: Option<(bool, String)>,
}

impl WorktreeTopBarModel {
    /// Creates an empty worktree top-bar model.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            current_project_id: None,
            active_worktree_id: None,
            items: Vec::new(),
            open_item_menu: None,
            open_item_menu_x: None,
            overflow_menu_open: false,
            last_finish_banner: None,
        }
    }

    /// Returns the horizontal anchor (`x` in logical pixels) of the open item menu, if known.
    #[must_use]
    pub const fn open_item_menu_x(&self) -> Option<i32> {
        self.open_item_menu_x
    }

    /// Toggles the item menu for `worktree_id` anchored horizontally at `anchor_x`.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "Window X coordinate in logical pixels fits well inside i32."
    )]
    pub fn toggle_item_menu_at(&mut self, worktree_id: WorktreeId, anchor_x: f32) {
        if self.open_item_menu.as_ref() == Some(&worktree_id) {
            self.open_item_menu = None;
            self.open_item_menu_x = None;
        } else {
            self.open_item_menu = Some(worktree_id);
            self.open_item_menu_x = Some(anchor_x.round() as i32);
        }
    }

    /// Whether the `▾ N` all-worktrees overflow popover is currently open.
    #[must_use]
    pub const fn is_overflow_menu_open(&self) -> bool {
        self.overflow_menu_open
    }

    /// Toggles the `▾ N` all-worktrees overflow popover.
    pub const fn toggle_overflow_menu(&mut self) {
        self.overflow_menu_open = !self.overflow_menu_open;
    }

    /// Closes the `▾ N` all-worktrees overflow popover.
    pub const fn close_overflow_menu(&mut self) {
        self.overflow_menu_open = false;
    }

    /// Returns the currently bound project identity, if any.
    #[must_use]
    pub const fn current_project_id(&self) -> Option<&ProjectId> {
        self.current_project_id.as_ref()
    }

    /// Returns the currently active worktree identity, if any.
    #[must_use]
    pub const fn active_worktree_id(&self) -> Option<&WorktreeId> {
        self.active_worktree_id.as_ref()
    }

    /// Returns all worktree items in display order (`main BASE` is always at index `0`).
    #[must_use]
    pub fn items(&self) -> &[WorktreeBarItem] {
        &self.items
    }

    /// Updates the displayed branch name of the active worktree pill after a Git checkout.
    pub fn set_active_branch(&mut self, branch: &str) {
        if let Some(active_id) = self.active_worktree_id.as_ref()
            && let Some(item) = self.items.iter_mut().find(|i| &i.worktree_id == active_id)
        {
            branch.clone_into(&mut item.branch);
        }
    }

    /// Returns the currently active [`WorktreeBarItem`], if any.
    #[must_use]
    pub fn active_item(&self) -> Option<&WorktreeBarItem> {
        let active = self.active_worktree_id.as_ref()?;
        self.items
            .iter()
            .find(|item| &item.worktree_id == active)
            .or_else(|| self.items.first())
    }

    /// Returns the worktree whose item menu (`⋯`) is currently open, if any.
    #[must_use]
    pub const fn open_item_menu(&self) -> Option<&WorktreeId> {
        self.open_item_menu.as_ref()
    }

    /// Returns the latest redacted finish status message `(succeeded, message)`, if any.
    #[must_use]
    pub fn last_finish_banner(&self) -> Option<(bool, &str)> {
        self.last_finish_banner
            .as_ref()
            .map(|(ok, msg)| (*ok, msg.as_str()))
    }

    /// Switches the bound project, clearing stale items and closing any open item menu.
    ///
    /// Returns `true` when the active project actually changed.
    pub fn set_project(&mut self, project_id: ProjectId) -> bool {
        if self.current_project_id.as_ref() == Some(&project_id) {
            return false;
        }
        self.current_project_id = Some(project_id);
        self.active_worktree_id = None;
        self.items.clear();
        self.open_item_menu = None;
        self.last_finish_banner = None;
        true
    }

    /// Applies a [`WorktreeBarSnapshot`] for the current project.
    ///
    /// Returns `false` and ignores the snapshot if it belongs to a different project than
    /// `self.current_project_id` (prevents stale cross-project overwrites).
    ///
    /// Always guarantees:
    /// - `main BASE` is placed at index `0` with [`WorktreeAccentSlot::Main`],
    /// - linked worktrees keep deterministic cool slots (`Wt1..=Wt4`),
    /// - `dirty_preview` entries are redacted via [`redact_sensitive_text`],
    /// - `active_worktree_id` falls back to `items[0]` (`main BASE`) if missing.
    pub fn apply_snapshot(&mut self, snapshot: WorktreeBarSnapshot) -> bool {
        if let Some(current) = &self.current_project_id
            && current != &snapshot.project_id
        {
            return false;
        }
        self.current_project_id = Some(snapshot.project_id.clone());

        let mut main_items = Vec::new();
        let mut linked_items = Vec::new();
        for mut item in snapshot.items {
            item.dirty_preview = item
                .dirty_preview
                .into_iter()
                .map(|line| redact_sensitive_text(&line))
                .collect();
            if item.is_main_base {
                item.accent = WorktreeAccentSlot::Main;
                main_items.push(item);
            } else {
                linked_items.push(item);
            }
        }

        for (idx, item) in linked_items.iter_mut().enumerate() {
            if item.accent == WorktreeAccentSlot::Main {
                item.accent = WorktreeAccentSlot::for_linked_index(idx);
            }
        }

        main_items.extend(linked_items);
        self.items = main_items;

        let active_exists = self
            .items
            .iter()
            .any(|item| item.worktree_id == snapshot.active_worktree_id);
        self.active_worktree_id = if active_exists {
            Some(snapshot.active_worktree_id)
        } else {
            self.items.first().map(|item| item.worktree_id.clone())
        };

        if let Some(menu_id) = &self.open_item_menu
            && !self.items.iter().any(|item| &item.worktree_id == menu_id)
        {
            self.open_item_menu = None;
        }
        true
    }

    /// Records a [`FinishOperationResult`] if it belongs to the current project.
    pub fn apply_finish_result(&mut self, result: &FinishOperationResult) -> bool {
        if let Some(current) = &self.current_project_id
            && current != &result.project_id
        {
            return false;
        }
        let redacted = redact_sensitive_text(&result.message);
        self.last_finish_banner = Some((result.succeeded, redacted));
        true
    }

    /// Toggles the per-item context menu (`⋯`) for `worktree_id`.
    pub fn toggle_item_menu(&mut self, worktree_id: WorktreeId) {
        if self.open_item_menu.as_ref() == Some(&worktree_id) {
            self.open_item_menu = None;
        } else if self
            .items
            .iter()
            .any(|item| item.worktree_id == worktree_id)
        {
            self.open_item_menu = Some(worktree_id);
        }
    }

    /// Closes any open per-item context menu.
    pub fn close_item_menu(&mut self) {
        self.open_item_menu = None;
    }

    /// Returns the enabled/disabled actions for the item menu of `worktree_id`.
    #[must_use]
    pub fn item_menu_actions(
        &self,
        worktree_id: &WorktreeId,
    ) -> Vec<(WorktreeItemMenuAction, bool)> {
        let Some(item) = self.items.iter().find(|i| &i.worktree_id == worktree_id) else {
            return Vec::new();
        };
        let can_copy = item.root_path.is_some();
        let can_finish = !item.is_main_base;
        let can_remove = !item.is_main_base && !item.is_locked;
        vec![
            (WorktreeItemMenuAction::Switch, true),
            (WorktreeItemMenuAction::OpenTerminalAgent, true),
            (WorktreeItemMenuAction::CopyPath, can_copy),
            (WorktreeItemMenuAction::Finish, can_finish),
            (WorktreeItemMenuAction::Remove, can_remove),
        ]
    }

    /// Computes single-row layout metrics for `viewport_width_px`.
    ///
    /// Always reports `height_px == WORKTREE_BAR_HEIGHT_PX` (`44.0`) and `row_count == 1`
    /// regardless of item count or viewport width.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "worktree item count is small (< 100), exact in f32"
    )]
    pub fn layout_metrics(&self, viewport_width_px: f32) -> WorktreeBarLayoutMetrics {
        let available = (viewport_width_px - RIGHT_CONTROLS_RESERVED_WIDTH_PX).max(0.0);
        let needed = (self.items.len() as f32) * ESTIMATED_ITEM_WIDTH_PX;
        WorktreeBarLayoutMetrics {
            height_px: WORKTREE_BAR_HEIGHT_PX,
            row_count: 1,
            item_count: self.items.len(),
            horizontal_overflow: needed > available,
        }
    }
}

/// Active input field inside [`NewTaskWorktreeModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NewTaskField {
    /// Branch short name (e.g. `feat/KOVA-097-task`).
    #[default]
    Branch,
    /// Optional base revision (e.g. `main`).
    BaseRef,
    /// Optional agent provider (`None`, `claude`, `codex`, `gemini`, custom).
    AgentProvider,
    /// Comma- or newline-separated allowlisted external symlink root paths.
    SymlinkAllowlist,
    /// Comma- or newline-separated `KEY=VALUE` environment overrides (non-secret).
    EnvOverrides,
    /// Optional port offset (`1..=9999`).
    PortOffset,
    /// Optional base port (`>= 1024`) validated for overflow with `port_offset`.
    BasePort,
}

impl NewTaskField {
    const ALL: [Self; 5] = [
        Self::Branch,
        Self::BaseRef,
        Self::EnvOverrides,
        Self::PortOffset,
        Self::BasePort,
    ];

    /// Next focusable field in modal tab order.
    #[must_use]
    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }
}

/// Built-in agent provider presets cycled in [`NewTaskWorktreeModal`].
const AGENT_PROVIDER_PRESETS: [Option<&str>; 4] =
    [None, Some("claude"), Some("codex"), Some("gemini")];

/// Maximum explicit port offset accepted before start.
pub const MAX_WORKTREE_PORT_OFFSET: u16 = 9999;

/// Result of feeding one key to [`NewTaskWorktreeModal::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewTaskKeyOutcome {
    /// `Esc`: close the modal without creating a worktree.
    Close,
    /// `Enter` with a valid configuration: emit [`WorktreeHostCommand::CreateTaskWorktree`].
    Submit(WorktreeHostCommand),
    /// Key was consumed (text input, backspace, field switch, or validation error shown).
    Consumed,
    /// Key ignored.
    Ignored,
}

/// Headless state for the `+ Task` (`⌘N`) modal dialog (`KOVA-097` / `KOVA-114`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskWorktreeModal {
    /// Target project for the new linked worktree.
    pub project_id: ProjectId,
    /// Proposed branch name.
    pub branch: String,
    /// Optional base revision (empty means repository `HEAD` / default base).
    pub base_ref: String,
    /// Optional agent provider label (e.g. `"claude"`, `"codex"`, `"gemini"`).
    pub agent_provider: Option<String>,
    /// Comma- or newline-separated external symlink allowlist paths.
    pub symlink_allowlist_input: String,
    /// Comma- or newline-separated `KEY=VALUE` environment overrides.
    pub env_overrides_input: String,
    /// Optional explicit port offset (`1..=9999`).
    pub port_offset_input: String,
    /// Optional base port (`>= 1024`) to validate against `port_offset`.
    pub base_port_input: String,
    /// Existing branch names in this project (used for pre-start collision rejection).
    pub existing_branches: Vec<String>,
    /// Available Git branches offered in the `Base ref` dropdown (`main`/`master` first).
    pub available_branches: Vec<String>,
    /// Whether the `Base ref` branch picker dropdown is currently expanded.
    pub base_dropdown_open: bool,
    /// Already reserved port offsets in this project (used for pre-start collision rejection).
    pub used_port_offsets: Vec<u16>,
    /// Currently focused input field.
    pub active_field: NewTaskField,
    /// Inline validation error, if any.
    pub error: Option<String>,
}

impl NewTaskWorktreeModal {
    /// Opens a fresh `+ Task` modal for `project_id`.
    #[must_use]
    pub fn new(project_id: ProjectId, default_base: Option<String>) -> Self {
        Self {
            project_id,
            branch: String::new(),
            base_ref: default_base.unwrap_or_else(|| "main".to_owned()),
            agent_provider: None,
            symlink_allowlist_input: String::new(),
            env_overrides_input: String::new(),
            port_offset_input: String::new(),
            base_port_input: String::new(),
            existing_branches: Vec::new(),
            available_branches: Vec::new(),
            base_dropdown_open: false,
            used_port_offsets: Vec::new(),
            active_field: NewTaskField::Branch,
            error: None,
        }
    }

    /// Supplies existing branch names and port offsets for pre-start collision checks.
    #[must_use]
    pub fn with_existing_state(
        mut self,
        existing_branches: Vec<String>,
        used_port_offsets: Vec<u16>,
    ) -> Self {
        self.existing_branches = existing_branches;
        self.used_port_offsets = used_port_offsets;
        self
    }

    /// Populates the `Base ref` branch dropdown and defaults `base_ref` to `master` or `main`
    /// when present in the repository.
    #[must_use]
    pub fn with_available_branches(mut self, branches: Vec<String>) -> Self {
        let mut ordered = Vec::with_capacity(branches.len());
        let mut seen = std::collections::HashSet::with_capacity(branches.len());
        for preferred in ["main", "master"] {
            if branches.iter().any(|b| b == preferred) && seen.insert(preferred.to_owned()) {
                ordered.push(preferred.to_owned());
            }
        }
        for branch in branches {
            if !branch.is_empty() && seen.insert(branch.clone()) {
                ordered.push(branch);
            }
        }
        if ordered.iter().any(|b| b == "main") {
            "main".clone_into(&mut self.base_ref);
        } else if ordered.iter().any(|b| b == "master") {
            "master".clone_into(&mut self.base_ref);
        } else if let Some(first) = ordered.first() {
            self.base_ref.clone_from(first);
        }
        self.available_branches = ordered;
        self
    }

    /// Sets the selected agent provider (`None` for shell-only worktree).
    pub fn set_agent_provider(&mut self, provider: Option<String>) {
        self.agent_provider = provider.and_then(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        self.error = None;
    }

    /// Cycles [`Self::agent_provider`] through `None -> claude -> codex -> gemini -> None`.
    pub fn cycle_agent_provider(&mut self) {
        let current = self.agent_provider.as_deref();
        let idx = AGENT_PROVIDER_PRESETS
            .iter()
            .position(|&preset| preset == current)
            .unwrap_or(0);
        self.agent_provider =
            AGENT_PROVIDER_PRESETS[(idx + 1) % AGENT_PROVIDER_PRESETS.len()].map(str::to_owned);
        self.error = None;
    }

    /// Validates all pre-start settings (branch, symlink allowlist, environment, port offset)
    /// and builds [`WorktreeHostCommand::CreateTaskWorktree`].
    ///
    /// # Errors
    /// Returns a validation error message when any field is malformed, unsafe, collides with
    /// existing branches/ports, or attempts to pass a secret-bearing environment variable.
    pub fn try_submit(&mut self) -> Result<WorktreeHostCommand, String> {
        let branch = self.branch.trim();
        if branch.is_empty() {
            return self.fail("Branch name is required");
        }
        if !is_valid_git_branch_name(branch) {
            return self.fail("Invalid Git branch name");
        }
        if self
            .existing_branches
            .iter()
            .any(|existing| existing == branch)
        {
            return self.fail(format!(
                "Branch `{branch}` already exists in an active worktree"
            ));
        }

        let base_trimmed = self.base_ref.trim();
        let base = if base_trimmed.is_empty() {
            None
        } else {
            Some(base_trimmed.to_owned())
        };

        let symlink_allowlist = match parse_symlink_allowlist(&self.symlink_allowlist_input) {
            Ok(list) => list,
            Err(msg) => return self.fail(msg),
        };

        let env_overrides = match parse_env_overrides(&self.env_overrides_input) {
            Ok(map) => map,
            Err(msg) => return self.fail(msg),
        };

        let port_offset =
            match parse_optional_port_offset(&self.port_offset_input, &self.used_port_offsets) {
                Ok(offset) => offset,
                Err(msg) => return self.fail(msg),
            };

        let base_port = match parse_optional_base_port(&self.base_port_input, port_offset) {
            Ok(port) => port,
            Err(msg) => return self.fail(msg),
        };

        let agent_provider = self
            .agent_provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        self.error = None;
        Ok(WorktreeHostCommand::CreateTaskWorktree {
            project_id: self.project_id.clone(),
            branch: branch.to_owned(),
            base,
            agent_provider,
            symlink_allowlist,
            env_overrides,
            port_offset,
            base_port,
        })
    }

    /// Handles a keyboard event inside the `+ Task` modal.
    pub fn handle_key(&mut self, key: &str, key_char: Option<&str>) -> NewTaskKeyOutcome {
        match key {
            "escape" => NewTaskKeyOutcome::Close,
            "enter" => match self.try_submit() {
                Ok(cmd) => NewTaskKeyOutcome::Submit(cmd),
                Err(_) => NewTaskKeyOutcome::Consumed,
            },
            "tab" => {
                self.active_field = self.active_field.next();
                NewTaskKeyOutcome::Consumed
            }
            "left" | "right" if self.active_field == NewTaskField::AgentProvider => {
                self.cycle_agent_provider();
                NewTaskKeyOutcome::Consumed
            }
            "backspace" => {
                if self.active_field == NewTaskField::AgentProvider {
                    if let Some(provider) = &mut self.agent_provider {
                        provider.pop();
                        if provider.is_empty() {
                            self.agent_provider = None;
                        }
                    }
                } else if let Some(target) = self.active_text_mut() {
                    target.pop();
                }
                self.error = None;
                NewTaskKeyOutcome::Consumed
            }
            _ => {
                if let Some(ch) = key_char
                    && !ch.is_empty()
                    && !ch.chars().any(char::is_control)
                {
                    if self.active_field == NewTaskField::AgentProvider {
                        self.agent_provider
                            .get_or_insert_with(String::new)
                            .push_str(ch);
                    } else if let Some(target) = self.active_text_mut() {
                        target.push_str(ch);
                    }
                    self.error = None;
                    NewTaskKeyOutcome::Consumed
                } else {
                    NewTaskKeyOutcome::Ignored
                }
            }
        }
    }

    fn active_text_mut(&mut self) -> Option<&mut String> {
        match self.active_field {
            NewTaskField::Branch => Some(&mut self.branch),
            NewTaskField::BaseRef => Some(&mut self.base_ref),
            NewTaskField::AgentProvider => None,
            NewTaskField::SymlinkAllowlist => Some(&mut self.symlink_allowlist_input),
            NewTaskField::EnvOverrides => Some(&mut self.env_overrides_input),
            NewTaskField::PortOffset => Some(&mut self.port_offset_input),
            NewTaskField::BasePort => Some(&mut self.base_port_input),
        }
    }

    fn fail<T>(&mut self, msg: impl Into<String>) -> Result<T, String> {
        let message = msg.into();
        self.error = Some(message.clone());
        Err(message)
    }
}

fn is_valid_git_branch_name(branch: &str) -> bool {
    !branch.contains(char::is_whitespace)
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.contains("@{")
        && !branch.starts_with('-')
        && !branch.starts_with('/')
        && !branch.ends_with('/')
        && !branch.ends_with('.')
        && !Path::new(branch)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        && !branch
            .chars()
            .any(|ch| matches!(ch, '\\' | '~' | '^' | ':' | '?' | '*' | '[' | '\0'))
}

fn parse_symlink_allowlist(raw: &str) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    for segment in raw.split([',', '\n']) {
        let entry = segment.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.contains('\0') {
            return Err("Symlink allowlist path must not contain NUL bytes".to_owned());
        }
        let path = Path::new(entry);
        if path
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(format!(
                "Unsafe symlink allowlist path `{entry}`: parent traversal (`..`) is forbidden"
            ));
        }
        if !path.is_absolute() {
            return Err(format!(
                "Unsafe symlink allowlist path `{entry}`: must be an absolute directory path"
            ));
        }
        let owned = path.to_path_buf();
        if !paths.contains(&owned) {
            paths.push(owned);
        }
    }
    Ok(paths)
}

fn parse_env_overrides(raw: &str) -> Result<BTreeMap<String, String>, String> {
    let mut overrides = BTreeMap::new();
    for segment in raw.split([',', '\n']) {
        let entry = segment.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((key_raw, val_raw)) = entry.split_once('=') else {
            return Err(format!(
                "Invalid environment entry `{entry}`: expected KEY=VALUE"
            ));
        };
        let key = key_raw.trim();
        let val = val_raw.trim();
        if key.is_empty() {
            return Err("Environment variable name must not be empty".to_owned());
        }
        if is_secret_key_name(key) {
            return Err(format!(
                "Secret-bearing environment variable `{key}` is forbidden; use OS keychain or runtime env references"
            ));
        }
        if contains_url_credentials(val) {
            return Err(format!(
                "Environment variable `{key}` contains embedded URL credentials"
            ));
        }
        overrides.insert(key.to_owned(), val.to_owned());
    }
    if !overrides.is_empty() {
        ChildProcessEnvironment::with_lookup(&overrides, |_| None)
            .map_err(|err| err.to_string())?;
    }
    Ok(overrides)
}

fn parse_optional_port_offset(raw: &str, used_offsets: &[u16]) -> Result<Option<u16>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let offset = trimmed.parse::<u16>().map_err(|_| {
        format!("Invalid port offset `{trimmed}`: expected integer 1..={MAX_WORKTREE_PORT_OFFSET}")
    })?;
    if offset == 0 || offset > MAX_WORKTREE_PORT_OFFSET {
        return Err(format!(
            "Port offset must be between 1 and {MAX_WORKTREE_PORT_OFFSET}"
        ));
    }
    if used_offsets.contains(&offset) {
        return Err(format!(
            "Port offset `{offset}` collides with an existing worktree"
        ));
    }
    Ok(Some(offset))
}

fn parse_optional_base_port(raw: &str, port_offset: Option<u16>) -> Result<Option<u16>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let base_port = trimmed
        .parse::<u16>()
        .map_err(|_| format!("Invalid base port `{trimmed}`: expected integer 1024..=65535"))?;
    if base_port < 1024 {
        return Err("Base port must be >= 1024 (unprivileged port)".to_owned());
    }
    if let Some(offset) = port_offset
        && base_port.checked_add(offset).is_none()
    {
        return Err(format!(
            "Base port {base_port} + offset {offset} exceeds TCP port range (65535)"
        ));
    }
    Ok(Some(base_port))
}

impl WorkspaceShell {
    /// Installs the host callback handling worktree top bar, blocked queue, and finish actions.
    pub fn set_worktree_host_sink(&mut self, sink: WorktreeHostSink) {
        self.worktree_host_sink = Some(sink);
    }

    /// Returns a read-only reference to the worktree top-bar model.
    #[must_use]
    pub const fn worktree_top_bar(&self) -> &WorktreeTopBarModel {
        &self.worktree_bar
    }

    /// Returns the currently open `+ Task` modal state, if any.
    #[must_use]
    pub const fn new_task_modal(&self) -> Option<&NewTaskWorktreeModal> {
        self.new_task_modal.as_ref()
    }

    /// Emits a [`WorktreeHostCommand`] if a host sink is attached.
    pub(crate) fn emit_worktree_command(&self, command: WorktreeHostCommand) {
        if let Some(sink) = &self.worktree_host_sink {
            sink(command);
        }
    }

    /// Switches the top-bar/popover context to `project_id`, closing open worktree popovers and
    /// clearing any pending `FinishConfirmation` so state never leaks across projects.
    pub fn switch_worktree_bar_project(
        &mut self,
        project_id: ProjectId,
        cx: &mut Context<'_, Self>,
    ) {
        if self.worktree_bar.set_project(project_id) {
            self.finish_menu.reset();
            self.new_task_modal = None;
            cx.notify();
        }
    }

    /// Applies a per-project [`WorktreeBarSnapshot`] to the top bar, rejecting stale snapshots
    /// from another project.
    pub fn apply_worktree_bar_snapshot(
        &mut self,
        snapshot: WorktreeBarSnapshot,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let applied = self.worktree_bar.apply_snapshot(snapshot);
        if applied {
            self.sync_sidebar_worktrees_from_active(cx);
            cx.notify();
        }
        applied
    }

    /// Applies a [`FinishOperationResult`] from `kova_app`.
    pub fn apply_finish_result(
        &mut self,
        result: &FinishOperationResult,
        cx: &mut Context<'_, Self>,
    ) {
        if self.worktree_bar.apply_finish_result(result) {
            cx.notify();
        }
    }

    /// Attaches the worktree top-bar popovers, blocked queue, finish menu, and `+ Task` modal.
    pub(crate) fn attach_worktree_overlays(
        &self,
        root: Div,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let root = match self.render_worktree_overflow_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_worktree_item_menu_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_finish_menu_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        let root = match self.render_blocked_queue_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        };
        match self.render_new_task_modal_overlay(p, cx) {
            Some(overlay) => root.child(overlay),
            None => root,
        }
    }

    /// Opens the `+ Task` (`⌘N`) modal for the active project.
    ///
    /// Resolves the target [`ProjectId`] from the bound worktree top bar, the active worktree
    /// context, or falls back to deriving it from `self.project.root()` so clicking `+ Task`
    /// works even before the first worktree snapshot arrives.
    pub fn open_new_task_modal(&mut self, cx: &mut Context<'_, Self>) {
        let Some(project_id) = resolve_new_task_project_id(
            self.worktree_bar.current_project_id(),
            self.active_worktree.as_ref().map(|k| &k.project_id),
            self.project.root(),
        ) else {
            return;
        };
        if self.worktree_bar.current_project_id().is_none() {
            let _ = self.worktree_bar.set_project(project_id.clone());
        }
        let default_base = self
            .worktree_bar
            .items()
            .first()
            .map(|item| item.branch.clone())
            .or_else(|| {
                (!self.status_bar.git_branch.is_empty()).then(|| self.status_bar.git_branch.clone())
            });
        let existing_branches: Vec<String> = self
            .worktree_bar
            .items()
            .iter()
            .map(|item| item.branch.clone())
            .collect();
        let mut available_branches: Vec<String> = Vec::new();
        let repo_opt = self.git_repo.clone().or_else(|| {
            self.canonical_project_root().and_then(|root| {
                kova_tools::git::GitRepository::discover(root)
                    .ok()
                    .map(Arc::new)
            })
        });
        if let Some(repo) = repo_opt
            && let Ok(list) = repo.branches()
        {
            available_branches.extend(list.local.into_iter().map(|b| b.name));
            available_branches.extend(list.remote.into_iter().map(|b| b.name));
        }
        if available_branches.is_empty() {
            if let Some(base) = &default_base {
                available_branches.push(base.clone());
            }
            available_branches.extend(existing_branches.iter().cloned());
        }
        self.worktree_bar.close_item_menu();
        self.finish_menu.close();
        self.blocked_queue.close();
        self.new_task_modal = Some(
            NewTaskWorktreeModal::new(project_id, default_base)
                .with_existing_state(existing_branches, Vec::new())
                .with_available_branches(available_branches),
        );
        cx.notify();
    }

    /// GPUI action handler for `⌘N` / `Ctrl+N` (`+ Task`).
    pub(super) fn new_task_worktree_action(
        &mut self,
        _: &crate::app_menu::NewTaskWorktree,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.open_new_task_modal(cx);
        if self.new_task_modal.is_some() {
            window.focus(&self.focus_handle);
        }
    }

    /// GPUI action handler for `⌘J` / `Ctrl+J` (`Blocked Queue`).
    pub(super) fn open_blocked_queue_action(
        &mut self,
        _: &crate::app_menu::OpenBlockedQueue,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.toggle_blocked_queue(cx);
    }

    /// Handles keyboard input while the `+ Task` modal is open.
    pub(crate) fn handle_new_task_modal_key(
        &mut self,
        keystroke: &Keystroke,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(modal) = &mut self.new_task_modal else {
            return false;
        };
        if keystroke.modifiers.platform || keystroke.modifiers.control || keystroke.modifiers.alt {
            if keystroke.key.as_str() == "escape" {
                self.new_task_modal = None;
                cx.notify();
            }
            cx.stop_propagation();
            return true;
        }
        match modal.handle_key(keystroke.key.as_str(), keystroke.key_char.as_deref()) {
            NewTaskKeyOutcome::Close => {
                self.new_task_modal = None;
                cx.stop_propagation();
                cx.notify();
                true
            }
            NewTaskKeyOutcome::Submit(cmd) => {
                self.new_task_modal = None;
                self.emit_worktree_command(cmd);
                cx.stop_propagation();
                cx.notify();
                true
            }
            NewTaskKeyOutcome::Consumed => {
                cx.stop_propagation();
                cx.notify();
                true
            }
            NewTaskKeyOutcome::Ignored => {
                cx.stop_propagation();
                true
            }
        }
    }

    /// Closes worktree top-bar popovers on outside click.
    pub(crate) fn handle_worktree_bar_outside_click(
        &mut self,
        _event: &MouseDownEvent,
        cx: &mut Context<'_, Self>,
    ) {
        let mut changed = false;
        if self.worktree_bar.open_item_menu().is_some() {
            self.worktree_bar.close_item_menu();
            changed = true;
        }
        if self.finish_menu.is_open() && self.finish_menu.confirmation().is_none() {
            self.finish_menu.close();
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Renders the unified single-row 44px top context bar (`#232529`) combining the macOS
    /// traffic-light inset, project stack & name, recessed worktree tray (`⌂ main BASE`, linked
    /// worktree pills, `+ Task`), global blocked queue, `⌘K`, and conditional `Finish ▾`.
    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI unified 44px top context bar"
    )]
    pub(crate) fn render_worktree_bar(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let theme = cx.global::<KovaTheme>();
        let active_accent_slot = self
            .worktree_bar
            .active_item()
            .map_or(WorktreeAccentSlot::Main, |item| item.accent);
        let active_accent_color = hsla_from_rgba(active_accent_slot.color(theme.worktree()));
        let panel_bg = hsla_from_rgba(theme.surfaces().island);
        let recessed_bg = hsla_from_rgba(theme.surfaces().input);
        let status = *theme.status();

        // Left: project stack icon + semibold project name (triggers project dropdown) + `›`
        let active_stack = self
            .project_rail
            .entries
            .iter()
            .find(|entry| entry.is_active)
            .map(|entry| entry.stack)
            .or_else(|| self.canonical_project_root().map(BuildSystemKind::detect))
            .unwrap_or(BuildSystemKind::Unknown);
        let project_name = self.canonical_project_name();
        let pill_bounds = Rc::clone(&self.project_pill_bounds);
        let dropdown_open = self.project_dropdown.is_some();

        let project_context = div()
            .flex_none()
            .flex()
            .flex_row()
            .flex_nowrap()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("titlebar-open-project")
                    .relative()
                    .h(px(28.0))
                    .pl(px(5.0))
                    .pr(px(8.0))
                    .rounded(px(6.0))
                    .bg(if dropdown_open { p.hover } else { panel_bg })
                    .hover(move |style| style.bg(p.hover))
                    .flex()
                    .flex_row()
                    .flex_nowrap()
                    .items_center()
                    .gap(px(7.0))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.toggle_project_dropdown(window, cx);
                    }))
                    .child(render_sidebar_stack_icon(
                        active_stack,
                        &project_name,
                        theme,
                    ))
                    .child(
                        div()
                            .max_w(px(180.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child(project_name),
                    )
                    .child(
                        gpui::canvas(
                            move |bounds, _, _| pill_bounds.set(Some(bounds)),
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    ),
            )
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(p.text_muted)
                    .child("›"),
            );

        // Center-Left: compact active worktree context pill (all worktrees live in the left
        // expandable Project & Worktree sidebar).
        let items = self.worktree_bar.items();
        let active_pill = self
            .worktree_bar
            .active_worktree_id()
            .and_then(|active_id| {
                items
                    .iter()
                    .enumerate()
                    .find(|(_, item)| &item.worktree_id == active_id)
            })
            .or_else(|| items.first().map(|item| (0, item)))
            .map_or_else(
                || {
                    div()
                        .flex_none()
                        .h(px(26.0))
                        .px(px(8.0))
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(hsla_from_rgba(theme.worktree().main))
                        .bg(p.active)
                        .flex()
                        .flex_row()
                        .flex_nowrap()
                        .items_center()
                        .gap(px(5.0))
                        .child(render_bar_branch_icon(p.text_secondary))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_primary)
                                .child("main"),
                        )
                        .child(
                            div()
                                .px(px(4.0))
                                .py(px(1.0))
                                .rounded(px(3.0))
                                .bg(recessed_bg)
                                .text_size(px(9.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_muted)
                                .child("BASE"),
                        )
                        .into_any_element()
                },
                |(idx, item)| {
                    self.render_worktree_pill(idx, item, p, cx)
                        .into_any_element()
                },
            );

        let new_task_btn = div()
            .id("worktree-new-task-btn")
            .flex_none()
            .w(px(26.0))
            .h(px(26.0))
            .rounded(px(5.0))
            .border_1()
            .border_color(p.border_subtle)
            .bg(panel_bg)
            .hover(move |style| style.bg(p.hover))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.worktree_bar.close_overflow_menu();
                this.open_new_task_modal(cx);
                if this.new_task_modal.is_some() {
                    window.focus(&this.focus_handle);
                }
            }))
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla_from_rgba(status.ready_running_connected_add))
                    .child("+"),
            );

        let worktree_tray = if self.is_database_studio_active() {
            let db_label = self
                .db_studio_active_source
                .as_ref()
                .and_then(|id| self.db_explorer.source_entry(id))
                .map_or_else(
                    || "Database Studio".to_owned(),
                    |e| format!("Database · {}", e.summary.config.effective_name()),
                );
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_row()
                .flex_nowrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .h(px(26.0))
                        .px(px(9.0))
                        .rounded(px(6.0))
                        .bg(p.active)
                        .border_1()
                        .border_color(p.border_subtle)
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_primary)
                        .child(crate::database::explorer::render_header_database_icon(
                            p.tab_indicator,
                        ))
                        .child(db_label),
                )
        } else if self.workspace_git_repos.len() >= 2 {
            let preferred_idx = self.preferred_workspace_repo_index();
            let active_repo = self
                .workspace_git_repos
                .get(preferred_idx)
                .or_else(|| self.workspace_git_repos.first());
            let repo_count = self.workspace_git_repos.len();
            let repo_label = active_repo.map_or_else(
                || format!("{repo_count} repos"),
                |r| format!("{} · {}", r.name, r.branch),
            );
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_row()
                .flex_nowrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .id("worktree-multi-repo-pill")
                        .flex_none()
                        .h(px(26.0))
                        .px(px(8.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(p.border_strong())
                        .bg(p.active)
                        .hover(move |s| s.bg(p.hover))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.open_branches_popup(window, cx);
                        }))
                        .child(render_bar_branch_icon(p.text_primary))
                        .child(
                            div()
                                .max_w(px(240.0))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_primary)
                                .child(repo_label),
                        )
                        .child(
                            div()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(recessed_bg)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text_secondary)
                                .child(format!("{repo_count} repos")),
                        )
                        .child(render_bar_chevron_down(p.text_secondary)),
                )
                .child(
                    div()
                        .id("worktree-multi-repo-pull")
                        .flex_none()
                        .h(px(26.0))
                        .px(px(8.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(p.border_subtle)
                        .bg(panel_bg)
                        .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .text_size(px(11.0))
                        .text_color(p.text_secondary)
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.pull_main_from_status_bar(cx);
                        }))
                        .child("Update All")
                        .child(
                            div()
                                .font_family("JetBrains Mono")
                                .text_size(px(9.5))
                                .text_color(p.text_muted)
                                .child(if cfg!(target_os = "macos") {
                                    "⌘T"
                                } else {
                                    "Ctrl+T"
                                }),
                        ),
                )
        } else {
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_row()
                .flex_nowrap()
                .items_center()
                .gap(px(6.0))
                .child(active_pill)
                .child(new_task_btn)
        };

        div()
            .w_full()
            .h(px(WORKTREE_BAR_HEIGHT_PX))
            .flex_none()
            .pl(px(TITLEBAR_LEFT_PADDING_PX))
            .pr(px(12.0))
            .bg(panel_bg)
            .border_b_2()
            .border_color(active_accent_color)
            .flex()
            .flex_row()
            .flex_nowrap()
            .items_center()
            .gap(px(8.0))
            .overflow_hidden()
            .child(project_context)
            .child(worktree_tray)
            .child(self.render_worktree_right_controls(p, cx))
    }

    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI worktree pill builder"
    )]
    fn render_worktree_pill(
        &self,
        idx: usize,
        item: &WorktreeBarItem,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<KovaTheme>();
        let is_active = self.worktree_bar.active_worktree_id() == Some(&item.worktree_id);
        let accent_color = hsla_from_rgba(item.accent.color(theme.worktree()));
        let attention_amber = hsla_from_rgba(theme.status().blocked_staging);
        let terminal_attention = item
            .root_path
            .as_deref()
            .map_or(0, |root| self.worktree_attention_count(root, cx));
        let recessed_bg = hsla_from_rgba(theme.surfaces().input);
        let project_id = item.project_id.clone();
        let worktree_id = item.worktree_id.clone();
        let menu_wt_id = item.worktree_id.clone();
        let right_click_wt_id = item.worktree_id.clone();
        let is_main_base = item.is_main_base;

        // Flat, low-noise pills: inactive items have no box border (only subtle hover);
        // active item gets elevated fill + cool worktree accent border.
        let mut pill = div()
            .id(("worktree-pill", idx))
            .flex_shrink_0()
            .h(px(26.0))
            .px(px(8.0))
            .rounded(px(5.0))
            .bg(if is_active { p.active } else { recessed_bg })
            .hover(move |style| style.bg(p.hover))
            .flex()
            .flex_row()
            .flex_nowrap()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.worktree_bar.close_item_menu();
                    this.worktree_bar.close_overflow_menu();
                    if is_main_base && is_active {
                        this.toggle_branches_popup(window, cx);
                    } else {
                        this.emit_worktree_command(WorktreeHostCommand::SelectWorktree {
                            project_id: project_id.clone(),
                            worktree_id: worktree_id.clone(),
                        });
                    }
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if is_main_base {
                        return;
                    }
                    cx.stop_propagation();
                    this.finish_menu.close();
                    this.worktree_bar.close_overflow_menu();
                    this.worktree_bar.toggle_item_menu_at(
                        right_click_wt_id.clone(),
                        f32::from(event.position.x),
                    );
                    cx.notify();
                }),
            );

        if is_active {
            pill = pill.border_1().border_color(accent_color);
        } else if terminal_attention > 0 {
            pill = pill.border_1().border_color(attention_amber);
        }

        if item.is_main_base {
            pill = pill
                .child(render_bar_branch_icon(if is_active {
                    p.text_primary
                } else {
                    p.text_muted
                }))
                .child(
                    div()
                        .max_w(px(110.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.0))
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_active {
                            p.text_primary
                        } else {
                            p.text_secondary
                        })
                        .child(item.branch.clone()),
                )
                .child(
                    div()
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(p.island)
                        .text_size(px(8.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_muted)
                        .child("BASE"),
                )
                .when(is_active, |el| {
                    el.child(render_bar_chevron_down(p.text_secondary))
                });
        } else {
            pill = pill
                .child(div().w(px(6.0)).h(px(6.0)).flex_none().rounded(px(3.0)).bg(
                    if terminal_attention > 0 {
                        attention_amber
                    } else {
                        accent_color
                    },
                ))
                .child(
                    div()
                        .max_w(px(130.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.0))
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_active {
                            p.text_primary
                        } else {
                            p.text_secondary
                        })
                        .child(item.branch.clone()),
                );
        }

        if terminal_attention > 0 {
            pill = pill.child(
                div()
                    .id(("worktree-pill-attention", idx))
                    .px(px(4.5))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(attention_amber)
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(hsla_from_rgba(theme.text().inverse))
                    .child(format!("▲ {terminal_attention}")),
            );
        }

        if item.changed_count > 0 {
            pill = pill.child(
                div()
                    .px(px(4.5))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(p.island)
                    .text_size(px(9.5))
                    .text_color(hsla_from_rgba(theme.status().working_modified_active_tool))
                    .child(item.changed_count.to_string()),
            );
        }

        if !item.is_main_base && is_active {
            pill = pill.child(
                div()
                    .id(("worktree-pill-menu", idx))
                    .px(px(3.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .hover(move |style| style.bg(p.hover).text_color(p.text_primary))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.finish_menu.close();
                            this.worktree_bar.close_overflow_menu();
                            this.worktree_bar.toggle_item_menu_at(
                                menu_wt_id.clone(),
                                f32::from(event.position.x),
                            );
                            cx.notify();
                        }),
                    )
                    .child("⋯"),
            );
        }

        pill
    }

    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI worktree bar right-side controls builder"
    )]
    fn render_worktree_right_controls(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let theme = cx.global::<KovaTheme>();
        let status = *theme.status();
        let blocked_count = self.blocked_queue.count() + self.total_terminal_attention_count(cx);
        let blocked_is_alert = blocked_count > 0;
        let blocked_surface = if blocked_is_alert {
            hsla_from_rgba(status.blocked_staging)
        } else {
            hsla_from_rgba(theme.surfaces().input)
        };
        let blocked_text = if blocked_is_alert {
            hsla_from_rgba(theme.text().inverse)
        } else {
            p.text_muted
        };
        let blocked_label = if blocked_is_alert {
            format!("▲ {blocked_count} blocked · ⌘J")
        } else {
            "✓ 0".to_owned()
        };
        let can_finish = self
            .worktree_bar
            .active_item()
            .is_some_and(|item| !item.is_main_base);

        let mut controls = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .flex_nowrap()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("worktree-blocked-queue-btn")
                    .h(px(28.0))
                    .px(px(9.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if blocked_is_alert {
                        hsla_from_rgba(status.blocked_staging)
                    } else {
                        p.border_subtle
                    })
                    .bg(blocked_surface)
                    .hover(move |style| style.opacity(0.92))
                    .flex()
                    .flex_row()
                    .flex_nowrap()
                    .items_center()
                    .gap(px(4.0))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        if this.blocked_queue.count() == 0
                            && this.total_terminal_attention_count(cx) > 0
                        {
                            this.jump_to_first_terminal_attention(window, cx);
                        } else {
                            this.toggle_blocked_queue(cx);
                        }
                    }))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(if blocked_is_alert {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(blocked_text)
                            .child(blocked_label),
                    ),
            )
            .child(
                div()
                    .id("topbar-command-palette-btn")
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(p.border_subtle)
                    .bg(hsla_from_rgba(theme.surfaces().input))
                    .hover(move |style| style.bg(p.hover))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .text_color(p.text_secondary)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(CommandPalette), cx);
                    })
                    .child("⌘K"),
            )
            .child({
                let terminal_open = self.terminal_panel_mode().is_open();
                let active_attention = self.active_worktree_attention_count(cx);
                let amber = hsla_from_rgba(status.blocked_staging);
                let mut btn = div()
                    .id("topbar-terminal-toggle-btn")
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if active_attention > 0 {
                        amber
                    } else if terminal_open {
                        p.border_focus
                    } else {
                        p.border_subtle
                    })
                    .bg(if terminal_open {
                        p.active
                    } else {
                        hsla_from_rgba(theme.surfaces().input)
                    })
                    .hover(move |style| style.bg(p.hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .cursor_pointer()
                    .font_family("JetBrains Mono")
                    .text_size(px(11.0))
                    .font_weight(if terminal_open || active_attention > 0 {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active_attention > 0 {
                        amber
                    } else if terminal_open {
                        p.text_primary
                    } else {
                        p.text_secondary
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.toggle_right_terminal(window, cx);
                    }))
                    .child(">_");
                if active_attention > 0 {
                    btn = btn.child(
                        div()
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(amber)
                            .text_size(px(9.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(hsla_from_rgba(theme.text().inverse))
                            .child(active_attention.to_string()),
                    );
                }
                btn
            });

        if can_finish {
            controls = controls.child(
                div()
                    .id("worktree-finish-btn")
                    .h(px(28.0))
                    .px(px(9.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(p.border_subtle)
                    .bg(p.island)
                    .hover(move |style| style.bg(p.hover))
                    .flex()
                    .flex_row()
                    .flex_nowrap()
                    .items_center()
                    .gap(px(4.0))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.toggle_finish_menu(cx);
                    }))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_primary)
                            .child("Finish ▾"),
                    ),
            );
        }

        controls
    }

    /// Renders the `▾ N` all-worktrees overflow popover when open.
    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI popover listing all project worktrees with status badges"
    )]
    pub(crate) fn render_worktree_overflow_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        if !self.worktree_bar.is_overflow_menu_open() {
            return None;
        }
        let items = self.worktree_bar.items();
        let active_id = self.worktree_bar.active_worktree_id();
        let theme = cx.global::<KovaTheme>();
        let attention_amber = hsla_from_rgba(theme.status().blocked_staging);

        let header = div()
            .h(px(30.0))
            .px(px(12.0))
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_muted)
                    .child(format!("WORKTREES ({})", items.len())),
            )
            .child(
                div()
                    .id("worktree-overflow-new-btn")
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla_from_rgba(theme.status().ready_running_connected_add))
                    .hover(move |s| s.bg(p.hover))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.worktree_bar.close_overflow_menu();
                        this.open_new_task_modal(cx);
                        if this.new_task_modal.is_some() {
                            window.focus(&this.focus_handle);
                        }
                    }))
                    .child("+ New"),
            );

        let mut list = div()
            .id("worktree-overflow-list")
            .max_h(px(380.0))
            .overflow_y_scroll()
            .py(px(4.0))
            .flex()
            .flex_col();

        for (idx, item) in items.iter().enumerate() {
            let is_active = active_id == Some(&item.worktree_id);
            let accent_color = hsla_from_rgba(item.accent.color(theme.worktree()));
            let terminal_attention = item
                .root_path
                .as_deref()
                .map_or(0, |root| self.worktree_attention_count(root, cx));
            let project_id = item.project_id.clone();
            let worktree_id = item.worktree_id.clone();
            let menu_wt_id = item.worktree_id.clone();

            let mut row = div()
                .id(("worktree-overflow-row", idx))
                .min_h(px(28.0))
                .px(px(10.0))
                .py(px(4.0))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .cursor_pointer()
                .bg(if is_active {
                    p.active
                } else {
                    hsla_from_rgba(theme.surfaces().elevated)
                })
                .hover(move |s| s.bg(p.hover))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.worktree_bar.close_overflow_menu();
                    this.emit_worktree_command(WorktreeHostCommand::SelectWorktree {
                        project_id: project_id.clone(),
                        worktree_id: worktree_id.clone(),
                    });
                    cx.notify();
                }));

            let left = div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .items_center()
                .gap(px(7.0))
                .child(if item.is_main_base {
                    div()
                        .w(px(12.0))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(render_bar_branch_icon(p.text_secondary))
                } else {
                    div().w(px(7.0)).h(px(7.0)).flex_none().rounded(px(3.5)).bg(
                        if terminal_attention > 0 {
                            attention_amber
                        } else {
                            accent_color
                        },
                    )
                })
                .child(
                    div()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.0))
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_active {
                            p.text_primary
                        } else {
                            p.text_secondary
                        })
                        .child(item.branch.clone()),
                );

            let mut right = div().flex().flex_none().items_center().gap(px(5.0));
            if item.is_main_base {
                right = right.child(
                    div()
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(p.island)
                        .text_size(px(8.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_muted)
                        .child("BASE"),
                );
            }
            if terminal_attention > 0 {
                right = right.child(
                    div()
                        .px(px(4.5))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(attention_amber)
                        .text_size(px(9.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(hsla_from_rgba(theme.text().inverse))
                        .child(format!("▲ {terminal_attention}")),
                );
            }
            if item.changed_count > 0 {
                right = right.child(
                    div()
                        .px(px(4.5))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(p.island)
                        .text_size(px(9.5))
                        .text_color(hsla_from_rgba(theme.status().working_modified_active_tool))
                        .child(item.changed_count.to_string()),
                );
            }
            if !item.is_main_base {
                right = right.child(
                    div()
                        .id(("worktree-overflow-item-menu", idx))
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .text_size(px(11.0))
                        .text_color(p.text_muted)
                        .hover(move |s| s.bg(p.island).text_color(p.text_primary))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.worktree_bar.close_overflow_menu();
                                this.worktree_bar.toggle_item_menu_at(
                                    menu_wt_id.clone(),
                                    f32::from(event.position.x),
                                );
                                cx.notify();
                            }),
                        )
                        .child("⋯"),
                );
            }
            row = row.child(left).child(right);
            list = list.child(row);
        }

        let card = div()
            .id("worktree-overflow-card")
            .absolute()
            .top(px(WORKTREE_BAR_HEIGHT_PX + 4.0))
            .right(px(210.0))
            .w(px(340.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(hsla_from_rgba(theme.borders().strong))
            .bg(hsla_from_rgba(theme.surfaces().elevated))
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(header)
            .child(list);

        Some(
            div()
                .id("worktree-overflow-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.worktree_bar.close_overflow_menu();
                        cx.notify();
                    }),
                )
                .child(card),
        )
    }

    /// Renders the per-worktree item context menu overlay when open.
    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI worktree item context menu with backdrop and action handlers"
    )]
    pub(crate) fn render_worktree_item_menu_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        let menu_wt_id = self.worktree_bar.open_item_menu()?.clone();
        let item = self
            .worktree_bar
            .items()
            .iter()
            .find(|i| i.worktree_id == menu_wt_id)?
            .clone();
        let actions = self.worktree_bar.item_menu_actions(&menu_wt_id);
        let theme = cx.global::<KovaTheme>();

        #[allow(
            clippy::cast_precision_loss,
            reason = "Window pixel coordinate is small and exact in f32."
        )]
        let anchor_left = self
            .worktree_bar
            .open_item_menu_x()
            .map_or(16.0, |x| ((x as f32) - 110.0).max(16.0));
        let mut card = div()
            .id("worktree-item-menu-card")
            .absolute()
            .top(px(WORKTREE_BAR_HEIGHT_PX + 4.0))
            .left(px(anchor_left))
            .w(px(220.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(hsla_from_rgba(theme.borders().strong))
            .bg(hsla_from_rgba(theme.surfaces().elevated))
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            });

        let is_active = self.worktree_bar.active_worktree_id() == Some(&item.worktree_id);
        let visible_actions: Vec<(WorktreeItemMenuAction, bool)> = actions
            .into_iter()
            .filter(|(action, _)| match action {
                WorktreeItemMenuAction::OpenTerminalAgent => false,
                WorktreeItemMenuAction::Switch => !is_active,
                _ => true,
            })
            .collect();

        for (idx, (action, enabled)) in visible_actions.into_iter().enumerate() {
            let item_clone = item.clone();
            let text_color = if !enabled {
                p.text_muted
            } else if action == WorktreeItemMenuAction::Remove {
                hsla_from_rgba(theme.status().error_breakpoint_destruction_prod)
            } else {
                p.text_primary
            };
            card =
                card.child(
                    div()
                        .id(("worktree-item-menu-row", idx))
                        .h(px(28.0))
                        .px(px(12.0))
                        .flex()
                        .items_center()
                        .text_size(px(12.0))
                        .text_color(text_color)
                        .when(enabled, |el| {
                            el.cursor_pointer()
                                .hover(move |style| style.bg(p.hover))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseDownEvent, _window, cx| {
                                        cx.stop_propagation();
                                        this.worktree_bar.close_item_menu();
                                        match action {
                                            WorktreeItemMenuAction::Switch => {
                                                this.emit_worktree_command(
                                                    WorktreeHostCommand::SelectWorktree {
                                                        project_id: item_clone.project_id.clone(),
                                                        worktree_id: item_clone.worktree_id.clone(),
                                                    },
                                                );
                                            }
                                            WorktreeItemMenuAction::OpenTerminalAgent => {
                                                this.emit_worktree_command(
                                                    WorktreeHostCommand::OpenWorktreeTerminal {
                                                        project_id: item_clone.project_id.clone(),
                                                        worktree_id: item_clone.worktree_id.clone(),
                                                    },
                                                );
                                            }
                                            WorktreeItemMenuAction::CopyPath => {
                                                if let Some(root) = &item_clone.root_path {
                                                    let path_str = root.display().to_string();
                                                    cx.write_to_clipboard(
                                                        gpui::ClipboardItem::new_string(
                                                            path_str.clone(),
                                                        ),
                                                    );
                                                    this.set_notice(
                                                        super::StatusKind::Info,
                                                        format!("Copied {path_str}"),
                                                        cx,
                                                    );
                                                }
                                            }
                                            WorktreeItemMenuAction::Finish => {
                                                this.finish_menu.open_for(item_clone.clone());
                                            }
                                            WorktreeItemMenuAction::Remove => {
                                                this.finish_menu.open_for(item_clone.clone());
                                                drop(this.finish_menu.select_action(
                                                    FinishActionKind::CleanupWorktree,
                                                ));
                                            }
                                        }
                                        cx.notify();
                                    }),
                                )
                        })
                        .child(action.label()),
                );
        }

        Some(
            div()
                .id("worktree-item-menu-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.worktree_bar.close_item_menu();
                        cx.notify();
                    }),
                )
                .child(card),
        )
    }

    /// Renders the `+ Task` (`⌘N`) modal overlay when open.
    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI modal dialog builder"
    )]
    pub(crate) fn render_new_task_modal_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        let modal = self.new_task_modal.as_ref()?;
        let theme = cx.global::<KovaTheme>();
        let status = *theme.status();
        let mut card = div()
            .id("new-task-worktree-card")
            .w(px(420.0))
            .p(px(16.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(hsla_from_rgba(theme.borders().strong))
            .bg(hsla_from_rgba(theme.surfaces().elevated))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_primary)
                    .child("New Worktree"),
            )
            .child(render_new_task_field(
                NewTaskField::Branch,
                "Branch name",
                &modal.branch,
                "feat/task-name",
                modal.active_field == NewTaskField::Branch,
                p,
                cx,
            ))
            .child(render_base_ref_dropdown(modal, p, cx))
            .child(render_new_task_field(
                NewTaskField::EnvOverrides,
                "Environment (KEY=VALUE, non-secret)",
                &modal.env_overrides_input,
                "SPRING_PROFILES_ACTIVE=dev",
                modal.active_field == NewTaskField::EnvOverrides,
                p,
                cx,
            ))
            .child(render_new_task_field(
                NewTaskField::PortOffset,
                "Port offset (1..=9999)",
                &modal.port_offset_input,
                "auto",
                modal.active_field == NewTaskField::PortOffset,
                p,
                cx,
            ))
            .child(render_new_task_field(
                NewTaskField::BasePort,
                "Base port (optional, >= 1024)",
                &modal.base_port_input,
                "8080",
                modal.active_field == NewTaskField::BasePort,
                p,
                cx,
            ));

        if let Some(err) = &modal.error {
            card = card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(hsla_from_rgba(status.error_breakpoint_destruction_prod))
                    .child(err.clone()),
            );
        }

        card = card.child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(
                    div()
                        .id("new-task-cancel-btn")
                        .h(px(28.0))
                        .px(px(12.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(p.border_subtle)
                        .bg(p.island)
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .text_color(p.text_secondary)
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.new_task_modal = None;
                            cx.notify();
                        }))
                        .child("Cancel"),
                )
                .child(
                    div()
                        .id("new-task-create-btn")
                        .h(px(28.0))
                        .px(px(12.0))
                        .rounded(px(6.0))
                        .bg(hsla_from_rgba(status.ready_running_connected_add))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .text_color(hsla_from_rgba(theme.text().inverse))
                        .font_weight(FontWeight::SEMIBOLD)
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            if let Some(modal) = &mut this.new_task_modal
                                && let Ok(cmd) = modal.try_submit()
                            {
                                this.new_task_modal = None;
                                this.emit_worktree_command(cmd);
                            }
                            cx.notify();
                        }))
                        .child("Create"),
                ),
        );

        Some(
            div()
                .id("new-task-worktree-scrim")
                .absolute()
                .inset_0()
                .bg(hsla_from_rgba(theme.surfaces().overlay))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _window, cx| {
                        this.new_task_modal = None;
                        cx.notify();
                    }),
                )
                .child(card),
        )
    }
}

/// Resolves the target [`ProjectId`] for opening the `+ Task` modal.
///
/// Prefers the worktree bar's bound project, then the active worktree context, and finally
/// derives the [`ProjectId`] from `project_root` so `+ Task` works immediately on any opened
/// project even before a worktree snapshot has arrived.
#[must_use]
pub fn resolve_new_task_project_id(
    bar_project_id: Option<&ProjectId>,
    active_worktree_project_id: Option<&ProjectId>,
    project_root: Option<&Path>,
) -> Option<ProjectId> {
    bar_project_id
        .cloned()
        .or_else(|| active_worktree_project_id.cloned())
        .or_else(|| {
            let root = project_root?;
            let paths = KovaPaths::resolve().ok()?;
            ProjectId::from_root(root, &paths).ok()
        })
}

fn render_bar_branch_icon(color: gpui::Hsla) -> gpui::AnyElement {
    crate::dock::project_icons::vector_icon(12.0, 12.0, move |ox, oy, window| {
        crate::dock::project_icons::stroke_segments(
            window,
            1.25,
            color,
            &[
                &[(3.5, 2.0), (3.5, 10.0)],
                &[(3.5, 7.6), (8.5, 5.2), (8.5, 2.8)],
            ],
            ox,
            oy,
        );
        crate::dock::project_icons::paint_outlined_rounded_rect(
            window,
            (ox, oy),
            (2.2, 1.2, 2.6, 2.6),
            1.3,
            1.2,
            color,
        );
        crate::dock::project_icons::paint_outlined_rounded_rect(
            window,
            (ox, oy),
            (7.2, 1.8, 2.6, 2.6),
            1.3,
            1.2,
            color,
        );
        crate::dock::project_icons::paint_outlined_rounded_rect(
            window,
            (ox, oy),
            (2.2, 8.2, 2.6, 2.6),
            1.3,
            1.2,
            color,
        );
    })
}

fn render_bar_chevron_down(color: gpui::Hsla) -> gpui::AnyElement {
    crate::dock::project_icons::vector_icon(10.0, 10.0, move |ox, oy, window| {
        crate::dock::project_icons::stroke_segments(
            window,
            1.3,
            color,
            &[&[(2.4, 3.8), (5.0, 6.4), (7.6, 3.8)]],
            ox,
            oy,
        );
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "declarative GPUI branch picker dropdown"
)]
fn render_base_ref_dropdown(
    modal: &NewTaskWorktreeModal,
    p: Palette,
    cx: &Context<'_, WorkspaceShell>,
) -> Div {
    let focused = modal.active_field == NewTaskField::BaseRef || modal.base_dropdown_open;
    let display_value = if modal.base_ref.is_empty() {
        "main".to_owned()
    } else {
        modal.base_ref.clone()
    };
    let chevron = if modal.base_dropdown_open {
        "▴"
    } else {
        "▾"
    };
    let mut container = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(p.text_secondary)
                .child("Base branch"),
        )
        .child(
            div()
                .id("new-worktree-base-branch-trigger")
                .h(px(30.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(if focused {
                    p.border_focus
                } else {
                    p.border_subtle
                })
                .bg(p.input)
                .hover(move |s| s.bg(p.hover))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .cursor_pointer()
                .text_size(px(12.0))
                .text_color(p.text_primary)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        if let Some(m) = this.new_task_modal.as_mut() {
                            m.active_field = NewTaskField::BaseRef;
                            m.base_dropdown_open = !m.base_dropdown_open;
                            m.error = None;
                        }
                        window.focus(&this.focus_handle);
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(display_value),
                )
                .child(
                    div()
                        .flex_none()
                        .pl(px(6.0))
                        .text_size(px(11.0))
                        .text_color(p.text_muted)
                        .child(chevron),
                ),
        );

    if modal.base_dropdown_open {
        let mut list = div()
            .id("new-worktree-base-branch-list")
            .max_h(px(180.0))
            .overflow_y_scroll()
            .py(px(4.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(hsla_from_rgba(cx.global::<KovaTheme>().borders().strong))
            .bg(p.input)
            .flex()
            .flex_col();
        for (idx, branch) in modal.available_branches.iter().enumerate() {
            let is_selected = branch == &modal.base_ref;
            let branch_value = branch.clone();
            list = list.child(
                div()
                    .id(("new-worktree-base-branch-opt", idx))
                    .px(px(8.0))
                    .py(px(4.0))
                    .text_size(px(12.0))
                    .text_color(if is_selected {
                        p.text_primary
                    } else {
                        p.text_secondary
                    })
                    .bg(if is_selected { p.active } else { p.input })
                    .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            if let Some(m) = this.new_task_modal.as_mut() {
                                m.base_ref.clone_from(&branch_value);
                                m.base_dropdown_open = false;
                                m.error = None;
                            }
                            window.focus(&this.focus_handle);
                            cx.notify();
                        }),
                    )
                    .child(branch.clone()),
            );
        }
        container = container.child(list);
    }

    container
}

fn render_new_task_field(
    field: NewTaskField,
    label: &'static str,
    value: &str,
    placeholder: &'static str,
    focused: bool,
    p: Palette,
    cx: &Context<'_, WorkspaceShell>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(p.text_secondary)
                .child(label),
        )
        .child(
            div()
                .h(px(30.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(if focused {
                    p.border_focus
                } else {
                    p.border_subtle
                })
                .bg(p.input)
                .flex()
                .items_center()
                .cursor_text()
                .text_size(px(12.0))
                .text_color(if value.is_empty() {
                    p.text_muted
                } else {
                    p.text_primary
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        if let Some(modal) = &mut this.new_task_modal {
                            modal.active_field = field;
                            window.focus(&this.focus_handle);
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }),
                )
                .child(if value.is_empty() {
                    placeholder.to_owned()
                } else {
                    value.to_owned()
                }),
        )
}
