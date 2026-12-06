//! Per-worktree headless state machine for the right Mini-Herdr panel (`KOVA-103`).
//!
//! Strict scope boundaries:
//! - Hosts **only** Herdr `Agent` and `Shell` sessions, keyed per `(ProjectId, WorktreeId)`.
//! - Never surfaces `Run`, `Test`, or `Debug` sessions or controls.
//! - Never provides a global AI chat panel outside a worktree context.
//! - Preserves per-worktree tabs, split layout, scroll offsets, ANSI output, drafts, and
//!   blocked prompt state across worktree switches (`A → B → A`).

use std::collections::BTreeMap;
use std::sync::Arc;

use kova_config::redact_sensitive_text;
use kova_core::{ProjectId, WorktreeContextKey, WorktreeId};
use kova_tools::herdr::{
    AgentProviderKind, BlockedKind, SessionAvailability, SessionId, SessionKind, SessionLifecycle,
    SessionSnapshot,
};

use super::ansi::{AnsiLine, parse_ansi_output};
use super::mentions::{
    MentionCandidate, MentionContext, apply_mention_completion, complete_mentions,
};

/// Tab categories available in the Mini-Herdr right panel.
///
/// Strictly limited to `Agent` and `Shell` — `Run`, `Test`, and `Debug` are never hosted here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MiniHerdrTabKind {
    /// Herdr AI coding agent sessions (`Claude`, `Codex`, `Gemini`).
    #[default]
    Agent,
    /// Herdr interactive shell sessions bound to the active worktree.
    Shell,
}

impl MiniHerdrTabKind {
    /// All Mini-Herdr panel tabs in display order.
    pub const ALL: [Self; 2] = [Self::Agent, Self::Shell];

    /// Human-readable tab label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Shell => "Shell",
        }
    }
}

/// Session launch menu items available in Mini-Herdr (`Claude` / `Codex` / `Gemini` / `Shell`).
///
/// Explicitly excludes `Run`, `Test`, and `Debug`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MiniHerdrLaunchItem {
    /// Anthropic Claude CLI agent.
    Claude,
    /// `OpenAI` Codex CLI agent (`--no-daemon`).
    Codex,
    /// Google Gemini CLI agent.
    Gemini,
    /// Interactive worktree shell.
    Shell,
}

impl MiniHerdrLaunchItem {
    /// Canonical launch menu entries in display order.
    pub const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Gemini, Self::Shell];

    /// Display label rendered in the launch menu.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Gemini => "Gemini",
            Self::Shell => "Shell",
        }
    }

    /// Compact glyph rendered beside the menu entry and session pill.
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Claude => "◈",
            Self::Codex => "◇",
            Self::Gemini => "✦",
            Self::Shell => "⌘",
        }
    }

    /// Which Mini-Herdr tab hosts sessions launched from this menu item.
    #[must_use]
    pub const fn tab_kind(self) -> MiniHerdrTabKind {
        match self {
            Self::Claude | Self::Codex | Self::Gemini => MiniHerdrTabKind::Agent,
            Self::Shell => MiniHerdrTabKind::Shell,
        }
    }

    /// Returns the corresponding [`AgentProviderKind`] for agent items, or `None` for `Shell`.
    #[must_use]
    pub const fn provider(self) -> Option<AgentProviderKind> {
        match self {
            Self::Claude => Some(AgentProviderKind::Claude),
            Self::Codex => Some(AgentProviderKind::Codex),
            Self::Gemini => Some(AgentProviderKind::Gemini),
            Self::Shell => None,
        }
    }
}

/// UI-side split layout mode inside the Mini-Herdr panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MiniHerdrSplitMode {
    /// Single full-height session view.
    #[default]
    Single,
    /// Two panes arranged side-by-side (left / right).
    Horizontal,
    /// Two panes stacked vertically (top / bottom).
    Vertical,
}

impl MiniHerdrSplitMode {
    /// Cycles `Single -> Vertical -> Horizontal -> Single`.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Single => Self::Vertical,
            Self::Vertical => Self::Horizontal,
            Self::Horizontal => Self::Single,
        }
    }

    /// Whether two panes are visible simultaneously.
    #[must_use]
    pub const fn is_split(self) -> bool {
        !matches!(self, Self::Single)
    }

    /// Short toolbar label describing this split layout.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Single => "Single",
            Self::Horizontal => "Split H",
            Self::Vertical => "Split V",
        }
    }
}

/// Identifies one of the two UI-side panes inside Mini-Herdr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MiniHerdrPaneId {
    /// Primary (always visible) pane.
    #[default]
    Primary,
    /// Secondary pane visible when [`MiniHerdrSplitMode::is_split`] is `true`.
    Secondary,
}

/// Explicit human decision on a Herdr OSC 7501 `blocked` prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockedDecision {
    /// Explicit human approval (`Y`).
    Approve,
    /// Explicit human denial (`N`).
    Deny,
}

impl BlockedDecision {
    /// Canonical input written to the blocked Herdr session upon explicit human click.
    #[must_use]
    pub const fn wire_input(self) -> &'static str {
        match self {
            Self::Approve => "y\n",
            Self::Deny => "n\n",
        }
    }

    /// Button label rendered in the blocked prompt banner.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Approve => "Y",
            Self::Deny => "N",
        }
    }
}

/// Blocked action banner state attached to a session awaiting human `Y/N` input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedPromptState {
    /// Optional Herdr blocked category (`permission`, `question`, `auth`).
    pub kind: Option<BlockedKind>,
    /// Short uppercase badge label.
    pub reason_badge: String,
    /// Redacted human-readable prompt summary.
    pub summary: String,
    /// Explicit human decision already submitted, if awaiting Herdr confirmation.
    pub submitted_decision: Option<BlockedDecision>,
}

/// Retained UI view state for a single Herdr `Agent` or `Shell` session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiniHerdrSessionView {
    /// Stable Herdr session identifier.
    pub session_id: SessionId,
    /// Tab category (`Agent` or `Shell`).
    pub tab_kind: MiniHerdrTabKind,
    /// Human-readable session title.
    pub title: String,
    /// Optional agent provider for `Agent` sessions.
    pub provider: Option<AgentProviderKind>,
    /// Latest lifecycle state reported by Herdr Core.
    pub lifecycle: SessionLifecycle,
    /// Latest availability state reported by Herdr Core.
    pub availability: SessionAvailability,
    /// Full retained raw ANSI output string.
    pub raw_output: String,
    /// Parsed ANSI lines derived from [`Self::raw_output`].
    pub parsed_lines: Vec<AnsiLine>,
    /// Active blocked action banner when `lifecycle` is `SessionLifecycle::Blocked`.
    pub blocked_prompt: Option<BlockedPromptState>,
}

impl MiniHerdrSessionView {
    /// Replaces the raw output buffer and reparses ANSI lines.
    pub fn set_output(&mut self, output: &str) {
        output.clone_into(&mut self.raw_output);
        self.parsed_lines = parse_ansi_output(&self.raw_output);
    }

    /// Appends incremental output and reparses ANSI lines.
    pub fn append_output(&mut self, chunk: &str) {
        self.raw_output.push_str(chunk);
        self.parsed_lines = parse_ansi_output(&self.raw_output);
    }

    /// Compact glyph representing this session's provider or shell role.
    #[must_use]
    pub const fn glyph(&self) -> &'static str {
        match &self.provider {
            Some(AgentProviderKind::Claude) => "◈",
            Some(AgentProviderKind::Codex) => "◇",
            Some(AgentProviderKind::Gemini) => "✦",
            Some(AgentProviderKind::Custom(_)) => "◆",
            None => "⌘",
        }
    }

    /// Returns `true` when this session is currently awaiting human `Y/N` confirmation.
    #[must_use]
    pub const fn is_blocked(&self) -> bool {
        self.blocked_prompt.is_some() || matches!(self.lifecycle, SessionLifecycle::Blocked { .. })
    }
}

/// Per-pane selection and scroll state preserved per worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiniHerdrPaneState {
    /// Pane slot identifier.
    pub pane_id: MiniHerdrPaneId,
    /// Session currently displayed in this pane, if any.
    pub session_id: Option<SessionId>,
    /// Top visible line index for vertical scroll persistence.
    pub scroll_offset: usize,
    /// Whether the pane automatically follows newly appended output lines.
    pub follow_tail: bool,
}

impl MiniHerdrPaneState {
    /// Creates a fresh empty pane state with tail-following enabled.
    #[must_use]
    pub const fn new(pane_id: MiniHerdrPaneId) -> Self {
        Self {
            pane_id,
            session_id: None,
            scroll_offset: 0,
            follow_tail: true,
        }
    }
}

/// Active `@` mention completion popup state inside a worktree's Mini-Herdr composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionPopupState {
    /// Filtered context-scoped candidates.
    pub candidates: Vec<MentionCandidate>,
    /// Highlighted candidate index.
    pub selected: usize,
}

impl MentionPopupState {
    /// Returns the currently highlighted candidate, if any.
    #[must_use]
    pub fn selected_candidate(&self) -> Option<&MentionCandidate> {
        self.candidates.get(self.selected)
    }

    /// Moves the selection by `delta` with wrap-around.
    pub fn move_selection(&mut self, delta: isize) {
        if self.candidates.is_empty() {
            self.selected = 0;
            return;
        }
        let len = self.candidates.len();
        let next = if delta >= 0 {
            (self.selected + delta.unsigned_abs()) % len
        } else {
            let step = delta.unsigned_abs() % len;
            (self.selected + len - step) % len
        };
        self.selected = next;
    }
}

/// Complete Mini-Herdr panel state scoped to a single `(ProjectId, WorktreeId)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiniHerdrWorktreeState {
    /// Selected top tab (`Agent` or `Shell`).
    pub active_tab: MiniHerdrTabKind,
    /// UI-side split mode (`Single`, `Horizontal`, or `Vertical`).
    pub split_mode: MiniHerdrSplitMode,
    /// Currently focused pane inside the panel.
    pub focused_pane: MiniHerdrPaneId,
    /// Primary pane state (session + scroll offset).
    pub primary_pane: MiniHerdrPaneState,
    /// Secondary pane state (session + scroll offset when split).
    pub secondary_pane: MiniHerdrPaneState,
    /// Whether the `+` launch menu (`Claude`/`Codex`/`Gemini`/`Shell`) is currently open.
    pub launch_menu_open: bool,
    /// Current draft text in the prompt composer.
    pub composer_input: String,
    /// Byte cursor position inside [`Self::composer_input`].
    pub composer_cursor: usize,
    /// Open `@` mention completion popup, if any.
    pub mention_popup: Option<MentionPopupState>,
    /// Retained Herdr `Agent` and `Shell` sessions for this worktree.
    pub sessions: BTreeMap<SessionId, MiniHerdrSessionView>,
    /// Stable display order of sessions in this worktree.
    pub session_order: Vec<SessionId>,
}

impl Default for MiniHerdrWorktreeState {
    fn default() -> Self {
        Self {
            active_tab: MiniHerdrTabKind::Agent,
            split_mode: MiniHerdrSplitMode::Single,
            focused_pane: MiniHerdrPaneId::Primary,
            primary_pane: MiniHerdrPaneState::new(MiniHerdrPaneId::Primary),
            secondary_pane: MiniHerdrPaneState::new(MiniHerdrPaneId::Secondary),
            launch_menu_open: false,
            composer_input: String::new(),
            composer_cursor: 0,
            mention_popup: None,
            sessions: BTreeMap::new(),
            session_order: Vec::new(),
        }
    }
}

impl MiniHerdrWorktreeState {
    /// Returns all sessions in this worktree belonging to `tab` in stable display order.
    #[must_use]
    pub fn sessions_for_tab(&self, tab: MiniHerdrTabKind) -> Vec<&MiniHerdrSessionView> {
        self.session_order
            .iter()
            .filter_map(|id| self.sessions.get(id))
            .filter(|s| s.tab_kind == tab)
            .collect()
    }

    /// Returns the pane state for `pane`.
    #[must_use]
    pub const fn pane(&self, pane: MiniHerdrPaneId) -> &MiniHerdrPaneState {
        match pane {
            MiniHerdrPaneId::Primary => &self.primary_pane,
            MiniHerdrPaneId::Secondary => &self.secondary_pane,
        }
    }

    /// Returns a mutable reference to the pane state for `pane`.
    pub const fn pane_mut(&mut self, pane: MiniHerdrPaneId) -> &mut MiniHerdrPaneState {
        match pane {
            MiniHerdrPaneId::Primary => &mut self.primary_pane,
            MiniHerdrPaneId::Secondary => &mut self.secondary_pane,
        }
    }

    /// Returns the session currently displayed in `pane`, falling back to the first session
    /// matching `active_tab` for the primary pane.
    #[must_use]
    pub fn session_in_pane(&self, pane: MiniHerdrPaneId) -> Option<&MiniHerdrSessionView> {
        let state = self.pane(pane);
        if let Some(id) = &state.session_id
            && let Some(view) = self.sessions.get(id)
        {
            return Some(view);
        }
        match pane {
            MiniHerdrPaneId::Primary => self.sessions_for_tab(self.active_tab).into_iter().next(),
            MiniHerdrPaneId::Secondary => {
                let primary_id = self.primary_pane.session_id.as_ref();
                self.session_order
                    .iter()
                    .filter(|id| Some(*id) != primary_id)
                    .find_map(|id| self.sessions.get(id))
                    .or_else(|| self.sessions_for_tab(self.active_tab).into_iter().next())
            }
        }
    }

    /// Returns the session currently targeted by the focused pane.
    #[must_use]
    pub fn focused_session(&self) -> Option<&MiniHerdrSessionView> {
        self.session_in_pane(self.focused_pane)
    }

    fn ensure_pane_defaults(&mut self) {
        if self
            .primary_pane
            .session_id
            .as_ref()
            .is_none_or(|id| !self.sessions.contains_key(id))
        {
            self.primary_pane.session_id = self
                .sessions_for_tab(self.active_tab)
                .first()
                .map(|s| s.session_id.clone())
                .or_else(|| self.session_order.first().cloned());
        }
        if self.split_mode.is_split()
            && self
                .secondary_pane
                .session_id
                .as_ref()
                .is_none_or(|id| !self.sessions.contains_key(id))
        {
            let primary_id = self.primary_pane.session_id.clone();
            self.secondary_pane.session_id = self
                .session_order
                .iter()
                .find(|id| Some((*id).clone()) != primary_id)
                .cloned()
                .or(primary_id);
        }
    }
}

/// Commands emitted by Mini-Herdr UI actions toward the host coordinator (`kova_app`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MiniHerdrHostCommand {
    /// Launch a new `Claude`, `Codex`, `Gemini`, or `Shell` session in `(project_id, worktree_id)`.
    LaunchSession {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Selected launch menu item.
        item: MiniHerdrLaunchItem,
    },
    /// Send a prompt or shell input line to an existing session (never with `force`).
    SendPrompt {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Target session identifier.
        session_id: SessionId,
        /// Prompt text to send.
        text: String,
    },
    /// Send an explicit human `Y` or `N` decision to a blocked session and update the global queue.
    RespondBlocked {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Blocked session identifier.
        session_id: SessionId,
        /// Explicit human `Y` / `N` decision.
        decision: BlockedDecision,
    },
    /// Open a clicked `File:line[:col]` reference in the matching physical worktree.
    OpenFileLink {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Raw path text extracted from output.
        path: String,
        /// 1-based line number.
        line: usize,
        /// Optional 1-based column number.
        column: Option<usize>,
    },
    /// Request a non-escalating `terminal.interrupt` on a running session.
    InterruptSession {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Target session identifier.
        session_id: SessionId,
    },
}

/// Host callback sink bridging Mini-Herdr UI actions to `kova_app`.
pub type MiniHerdrHostSink = Arc<dyn Fn(MiniHerdrHostCommand) + Send + Sync>;

/// Top-level headless Mini-Herdr right-panel model owning per-worktree state.
///
/// There is intentionally **no** global AI chat state: every session, tab selection, split
/// configuration, scroll position, composer draft, and ANSI output buffer lives strictly under
/// a [`WorktreeContextKey`].
#[derive(Debug, Clone, Default)]
pub struct MiniHerdrPanelModel {
    is_open: bool,
    active_worktree: Option<WorktreeContextKey>,
    worktrees: BTreeMap<WorktreeContextKey, MiniHerdrWorktreeState>,
}

impl MiniHerdrPanelModel {
    /// Creates a new Mini-Herdr panel model (closed until opened or bound to a worktree).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the right Mini-Herdr panel is currently visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.is_open
    }

    /// Sets whether the right Mini-Herdr panel is visible.
    pub const fn set_open(&mut self, open: bool) {
        self.is_open = open;
    }

    /// Toggles the visibility of the right Mini-Herdr panel.
    pub const fn toggle_open(&mut self) {
        self.is_open = !self.is_open;
    }

    /// Returns the currently active `(ProjectId, WorktreeId)` key, if bound.
    #[must_use]
    pub const fn active_worktree(&self) -> Option<&WorktreeContextKey> {
        self.active_worktree.as_ref()
    }

    /// Switches the active worktree context while preserving every outgoing worktree's tabs,
    /// split mode, scroll offsets, ANSI output, drafts, and blocked state.
    pub fn set_active_worktree(&mut self, key: WorktreeContextKey) {
        self.worktrees.entry(key.clone()).or_default();
        self.active_worktree = Some(key);
    }

    /// Returns the active worktree's Mini-Herdr state, if bound.
    #[must_use]
    pub fn active_state(&self) -> Option<&MiniHerdrWorktreeState> {
        let key = self.active_worktree.as_ref()?;
        self.worktrees.get(key)
    }

    /// Returns a mutable reference to the active worktree's Mini-Herdr state, if bound.
    pub fn active_state_mut(&mut self) -> Option<&mut MiniHerdrWorktreeState> {
        let key = self.active_worktree.as_ref()?;
        self.worktrees.get_mut(key)
    }

    /// Returns the retained state for a specific worktree key (active or background).
    #[must_use]
    pub fn worktree_state(&self, key: &WorktreeContextKey) -> Option<&MiniHerdrWorktreeState> {
        self.worktrees.get(key)
    }

    /// Switches the active worktree's `Agent` / `Shell` tab and aligns the primary pane when needed.
    pub fn select_tab(&mut self, tab: MiniHerdrTabKind) {
        let Some(state) = self.active_state_mut() else {
            return;
        };
        state.active_tab = tab;
        let current_matches = state
            .primary_pane
            .session_id
            .as_ref()
            .and_then(|id| state.sessions.get(id))
            .is_some_and(|s| s.tab_kind == tab);
        if !current_matches {
            state.primary_pane.session_id = state
                .sessions_for_tab(tab)
                .first()
                .map(|s| s.session_id.clone());
        }
    }

    /// Toggles the `+` launch menu (`Claude` / `Codex` / `Gemini` / `Shell`).
    pub fn toggle_launch_menu(&mut self) {
        if let Some(state) = self.active_state_mut() {
            state.launch_menu_open = !state.launch_menu_open;
        }
    }

    /// Closes the `+` launch menu if open.
    pub fn close_launch_menu(&mut self) {
        if let Some(state) = self.active_state_mut() {
            state.launch_menu_open = false;
        }
    }

    /// Selects a launch menu item and emits a worktree-scoped [`MiniHerdrHostCommand::LaunchSession`].
    #[must_use]
    pub fn launch_item(&mut self, item: MiniHerdrLaunchItem) -> Option<MiniHerdrHostCommand> {
        let key = self.active_worktree.clone()?;
        if let Some(state) = self.worktrees.get_mut(&key) {
            state.launch_menu_open = false;
            state.active_tab = item.tab_kind();
        }
        Some(MiniHerdrHostCommand::LaunchSession {
            project_id: key.project_id,
            worktree_id: key.worktree_id,
            item,
        })
    }

    /// Sets the active worktree's UI-side split mode (`Single`, `Horizontal`, `Vertical`).
    pub fn set_split_mode(&mut self, mode: MiniHerdrSplitMode) {
        let Some(state) = self.active_state_mut() else {
            return;
        };
        state.split_mode = mode;
        if !mode.is_split() {
            state.focused_pane = MiniHerdrPaneId::Primary;
        }
        state.ensure_pane_defaults();
    }

    /// Cycles the active worktree's split mode (`Single -> Vertical -> Horizontal -> Single`).
    pub fn cycle_split_mode(&mut self) {
        let Some(next) = self.active_state().map(|s| s.split_mode.next()) else {
            return;
        };
        self.set_split_mode(next);
    }

    /// Focuses `pane` inside the active worktree.
    pub fn focus_pane(&mut self, pane: MiniHerdrPaneId) {
        if let Some(state) = self.active_state_mut() {
            if pane == MiniHerdrPaneId::Secondary && !state.split_mode.is_split() {
                return;
            }
            state.focused_pane = pane;
        }
    }

    /// Assigns `session_id` to `pane` inside the active worktree.
    pub fn assign_pane_session(&mut self, pane: MiniHerdrPaneId, session_id: SessionId) {
        let Some(state) = self.active_state_mut() else {
            return;
        };
        if let Some(view) = state.sessions.get(&session_id) {
            let tab = view.tab_kind;
            if pane == MiniHerdrPaneId::Primary {
                state.active_tab = tab;
            }
            state.pane_mut(pane).session_id = Some(session_id);
        }
    }

    /// Updates the vertical scroll offset and tail-follow flag for `pane` in the active worktree.
    pub fn set_pane_scroll(
        &mut self,
        pane: MiniHerdrPaneId,
        scroll_offset: usize,
        follow_tail: bool,
    ) {
        if let Some(state) = self.active_state_mut() {
            let pane_state = state.pane_mut(pane);
            pane_state.scroll_offset = scroll_offset;
            pane_state.follow_tail = follow_tail;
        }
    }

    /// Adjusts `pane`'s scroll offset by `delta` lines, clamping to valid line bounds.
    pub fn scroll_pane_by(&mut self, pane: MiniHerdrPaneId, delta: isize) {
        let Some(state) = self.active_state_mut() else {
            return;
        };
        let max_line = state
            .session_in_pane(pane)
            .map_or(0, |s| s.parsed_lines.len().saturating_sub(1));
        let pane_state = state.pane_mut(pane);
        let next = if delta >= 0 {
            pane_state
                .scroll_offset
                .saturating_add(delta.unsigned_abs())
                .min(max_line)
        } else {
            pane_state
                .scroll_offset
                .saturating_sub(delta.unsigned_abs())
        };
        pane_state.scroll_offset = next;
        pane_state.follow_tail = next >= max_line;
    }

    /// Synchronizes Herdr `Agent` and `Shell` session snapshots for `key` without discarding
    /// retained ANSI output or scroll positions.
    pub fn ingest_sessions(&mut self, key: &WorktreeContextKey, snapshots: &[SessionSnapshot]) {
        let state = self.worktrees.entry(key.clone()).or_default();
        let mut seen_order = Vec::with_capacity(snapshots.len());

        for snap in snapshots {
            let (tab_kind, title, provider) = match &snap.binding.kind {
                SessionKind::Agent(spec) => {
                    let label = snap
                        .binding
                        .name
                        .clone()
                        .unwrap_or_else(|| capitalize_provider(&spec.provider));
                    (MiniHerdrTabKind::Agent, label, Some(spec.provider.clone()))
                }
                SessionKind::Shell => {
                    let label = snap
                        .binding
                        .name
                        .clone()
                        .unwrap_or_else(|| "Shell".to_owned());
                    (MiniHerdrTabKind::Shell, label, None)
                }
            };

            let blocked_prompt = match &snap.lifecycle {
                SessionLifecycle::Blocked { kind, summary } => {
                    Some(build_blocked_prompt(kind.clone(), summary.as_deref()))
                }
                _ => None,
            };

            let id = snap.binding.session_id.clone();
            seen_order.push(id.clone());

            if let Some(existing) = state.sessions.get_mut(&id) {
                existing.tab_kind = tab_kind;
                existing.title = title;
                existing.provider = provider;
                existing.lifecycle = snap.lifecycle.clone();
                existing.availability = snap.availability;
                existing.blocked_prompt = blocked_prompt;
            } else {
                state.sessions.insert(
                    id.clone(),
                    MiniHerdrSessionView {
                        session_id: id,
                        tab_kind,
                        title,
                        provider,
                        lifecycle: snap.lifecycle.clone(),
                        availability: snap.availability,
                        raw_output: String::new(),
                        parsed_lines: Vec::new(),
                        blocked_prompt,
                    },
                );
            }
        }

        for id in seen_order {
            if !state.session_order.contains(&id) {
                state.session_order.push(id);
            }
        }
        state.ensure_pane_defaults();
    }

    /// Replaces the retained ANSI output for `session_id` in `key` (works for both active and
    /// inactive worktrees so output persists across context switches).
    pub fn apply_session_output(
        &mut self,
        key: &WorktreeContextKey,
        session_id: &SessionId,
        output: &str,
    ) {
        let state = self.worktrees.entry(key.clone()).or_default();
        if let Some(session) = state.sessions.get_mut(session_id) {
            session.set_output(output);
            let max_line = session.parsed_lines.len().saturating_sub(1);
            if state.primary_pane.session_id.as_ref() == Some(session_id)
                && state.primary_pane.follow_tail
            {
                state.primary_pane.scroll_offset = max_line;
            }
            if state.secondary_pane.session_id.as_ref() == Some(session_id)
                && state.secondary_pane.follow_tail
            {
                state.secondary_pane.scroll_offset = max_line;
            }
        }
    }

    /// Appends incremental ANSI output to `session_id` in `key`.
    pub fn append_session_output(
        &mut self,
        key: &WorktreeContextKey,
        session_id: &SessionId,
        chunk: &str,
    ) {
        let state = self.worktrees.entry(key.clone()).or_default();
        if let Some(session) = state.sessions.get_mut(session_id) {
            session.append_output(chunk);
            let max_line = session.parsed_lines.len().saturating_sub(1);
            if state.primary_pane.session_id.as_ref() == Some(session_id)
                && state.primary_pane.follow_tail
            {
                state.primary_pane.scroll_offset = max_line;
            }
            if state.secondary_pane.session_id.as_ref() == Some(session_id)
                && state.secondary_pane.follow_tail
            {
                state.secondary_pane.scroll_offset = max_line;
            }
        }
    }

    /// Marks `session_id` in `key` as blocked, surfacing the `Y/N` banner for human review.
    pub fn mark_session_blocked(
        &mut self,
        key: &WorktreeContextKey,
        session_id: &SessionId,
        kind: Option<BlockedKind>,
        summary: Option<String>,
    ) {
        let state = self.worktrees.entry(key.clone()).or_default();
        if let Some(session) = state.sessions.get_mut(session_id) {
            let prompt = build_blocked_prompt(kind.clone(), summary.as_deref());
            session.lifecycle = SessionLifecycle::Blocked { kind, summary };
            session.blocked_prompt = Some(prompt);
        }
    }

    /// Clears a session's blocked banner after explicit human resolution or lifecycle transition.
    pub fn clear_session_blocked(
        &mut self,
        key: &WorktreeContextKey,
        session_id: &SessionId,
        next_lifecycle: SessionLifecycle,
    ) {
        if let Some(state) = self.worktrees.get_mut(key)
            && let Some(session) = state.sessions.get_mut(session_id)
        {
            session.lifecycle = next_lifecycle;
            session.blocked_prompt = None;
        }
    }

    /// Handles an explicit human `Y` or `N` click on a blocked session inside the active worktree.
    ///
    /// Returns [`MiniHerdrHostCommand::RespondBlocked`] so the host sends the explicit human
    /// decision and updates the global `Blocked` queue.
    #[must_use]
    pub fn respond_blocked(
        &mut self,
        session_id: &SessionId,
        decision: BlockedDecision,
    ) -> Option<MiniHerdrHostCommand> {
        let key = self.active_worktree.clone()?;
        let state = self.worktrees.get_mut(&key)?;
        let session = state.sessions.get_mut(session_id)?;
        if !session.is_blocked() {
            return None;
        }
        if let Some(prompt) = &mut session.blocked_prompt {
            prompt.submitted_decision = Some(decision);
        }
        Some(MiniHerdrHostCommand::RespondBlocked {
            project_id: key.project_id,
            worktree_id: key.worktree_id,
            session_id: session_id.clone(),
            decision,
        })
    }

    /// Focuses `session_id` inside the active worktree (switching to its `Agent`/`Shell` tab).
    pub fn focus_session(&mut self, session_id: &SessionId) -> bool {
        let Some(state) = self.active_state_mut() else {
            return false;
        };
        let Some(tab_kind) = state.sessions.get(session_id).map(|s| s.tab_kind) else {
            return false;
        };
        state.active_tab = tab_kind;
        state.primary_pane.session_id = Some(session_id.clone());
        state.focused_pane = MiniHerdrPaneId::Primary;
        self.is_open = true;
        true
    }

    /// Replaces the active worktree's composer text and refreshes `@` mention completions.
    pub fn set_composer_input(
        &mut self,
        text: String,
        cursor: usize,
        mention_ctx: Option<&MentionContext>,
    ) {
        let Some(state) = self.active_state_mut() else {
            return;
        };
        state.composer_cursor = cursor.min(text.len());
        state.composer_input = text;
        refresh_mention_popup(state, mention_ctx);
    }

    /// Inserts `chunk` at the composer cursor in the active worktree and refreshes `@` mentions.
    pub fn insert_composer_text(&mut self, chunk: &str, mention_ctx: Option<&MentionContext>) {
        let Some(state) = self.active_state_mut() else {
            return;
        };
        let pos = state.composer_cursor.min(state.composer_input.len());
        if !state.composer_input.is_char_boundary(pos) {
            return;
        }
        state.composer_input.insert_str(pos, chunk);
        state.composer_cursor = pos + chunk.len();
        refresh_mention_popup(state, mention_ctx);
    }

    /// Deletes one character before the composer cursor in the active worktree.
    pub fn backspace_composer(&mut self, mention_ctx: Option<&MentionContext>) {
        let Some(state) = self.active_state_mut() else {
            return;
        };
        let pos = state.composer_cursor.min(state.composer_input.len());
        if pos == 0 || !state.composer_input.is_char_boundary(pos) {
            return;
        }
        let Some((prev_idx, _)) = state.composer_input[..pos].char_indices().next_back() else {
            return;
        };
        state.composer_input.replace_range(prev_idx..pos, "");
        state.composer_cursor = prev_idx;
        refresh_mention_popup(state, mention_ctx);
    }

    /// Moves the highlight inside the open `@` mention popup.
    pub fn move_mention_selection(&mut self, delta: isize) {
        if let Some(state) = self.active_state_mut()
            && let Some(popup) = &mut state.mention_popup
        {
            popup.move_selection(delta);
        }
    }

    /// Accepts the currently highlighted `@` mention candidate into the composer.
    pub fn accept_selected_mention(&mut self) -> bool {
        let Some(state) = self.active_state_mut() else {
            return false;
        };
        let Some(candidate) = state
            .mention_popup
            .as_ref()
            .and_then(MentionPopupState::selected_candidate)
            .cloned()
        else {
            return false;
        };
        let (updated, next_cursor) =
            apply_mention_completion(&state.composer_input, state.composer_cursor, &candidate);
        state.composer_input = updated;
        state.composer_cursor = next_cursor;
        state.mention_popup = None;
        true
    }

    /// Dismisses the `@` mention popup without modifying composer text.
    pub fn dismiss_mention_popup(&mut self) {
        if let Some(state) = self.active_state_mut() {
            state.mention_popup = None;
        }
    }

    /// Submits the active worktree's composer text to the focused session.
    ///
    /// Clears the composer only when a target session exists and input is non-empty.
    #[must_use]
    pub fn submit_composer(&mut self) -> Option<MiniHerdrHostCommand> {
        let key = self.active_worktree.clone()?;
        let state = self.worktrees.get_mut(&key)?;
        let text = state.composer_input.trim().to_owned();
        if text.is_empty() {
            return None;
        }
        let session_id = state.focused_session()?.session_id.clone();
        state.composer_input.clear();
        state.composer_cursor = 0;
        state.mention_popup = None;
        Some(MiniHerdrHostCommand::SendPrompt {
            project_id: key.project_id,
            worktree_id: key.worktree_id,
            session_id,
            text,
        })
    }

    /// Builds a worktree-scoped [`MiniHerdrHostCommand::OpenFileLink`] for a clicked `File:line`.
    #[must_use]
    pub fn open_file_link(
        &self,
        path: &str,
        line: usize,
        column: Option<usize>,
    ) -> Option<MiniHerdrHostCommand> {
        let key = self.active_worktree.clone()?;
        Some(MiniHerdrHostCommand::OpenFileLink {
            project_id: key.project_id,
            worktree_id: key.worktree_id,
            path: path.to_owned(),
            line,
            column,
        })
    }

    /// Builds a [`MiniHerdrHostCommand::InterruptSession`] for the focused session.
    #[must_use]
    pub fn interrupt_focused_session(&self) -> Option<MiniHerdrHostCommand> {
        let key = self.active_worktree.clone()?;
        let session_id = self
            .worktrees
            .get(&key)?
            .focused_session()?
            .session_id
            .clone();
        Some(MiniHerdrHostCommand::InterruptSession {
            project_id: key.project_id,
            worktree_id: key.worktree_id,
            session_id,
        })
    }
}

fn refresh_mention_popup(state: &mut MiniHerdrWorktreeState, mention_ctx: Option<&MentionContext>) {
    let Some(ctx) = mention_ctx else {
        state.mention_popup = None;
        return;
    };
    let candidates = complete_mentions(&state.composer_input, state.composer_cursor, ctx);
    if candidates.is_empty() {
        state.mention_popup = None;
    } else {
        let prev_sel = state.mention_popup.as_ref().map_or(0, |p| p.selected);
        state.mention_popup = Some(MentionPopupState {
            selected: prev_sel.min(candidates.len().saturating_sub(1)),
            candidates,
        });
    }
}

fn capitalize_provider(provider: &AgentProviderKind) -> String {
    match provider {
        AgentProviderKind::Claude => "Claude".to_owned(),
        AgentProviderKind::Codex => "Codex".to_owned(),
        AgentProviderKind::Gemini => "Gemini".to_owned(),
        AgentProviderKind::Custom(name) => redact_sensitive_text(name),
    }
}

fn build_blocked_prompt(kind: Option<BlockedKind>, summary: Option<&str>) -> BlockedPromptState {
    let reason_badge = match &kind {
        Some(BlockedKind::Permission) => "PERMISSION".to_owned(),
        Some(BlockedKind::Question) => "QUESTION".to_owned(),
        Some(BlockedKind::Auth) => "AUTH".to_owned(),
        Some(BlockedKind::Other(other)) => redact_sensitive_text(&other.to_ascii_uppercase()),
        None => "BLOCKED".to_owned(),
    };
    let summary_text = summary.map_or_else(
        || "Action requires explicit Y/N confirmation".to_owned(),
        redact_sensitive_text,
    );
    BlockedPromptState {
        kind,
        reason_badge,
        summary: summary_text,
        submitted_decision: None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use kova_core::{ProjectId, WorktreeId};
    use kova_tools::herdr::{
        AgentProviderSpec, CoreIdentity, QualifiedTerminalRef, SessionBinding,
    };

    use super::*;

    fn test_paths() -> kova_config::KovaPaths {
        let base = std::env::temp_dir().join(format!("kova-103-mdl-ids-{}", std::process::id()));
        if let Ok(paths) = kova_config::KovaPaths::from_roots(
            base.join("cfg"),
            base.join("data"),
            base.join("cache"),
        ) {
            paths
        } else {
            unreachable!("temp dir paths should always resolve")
        }
    }

    fn pid(name: &str) -> ProjectId {
        let dir = std::env::temp_dir()
            .join(format!("kova-103-mdl-ids-{}", std::process::id()))
            .join(name);
        drop(std::fs::create_dir_all(&dir));
        if let Ok(id) = ProjectId::from_root(&dir, &test_paths()) {
            id
        } else {
            unreachable!("temp dir project id should resolve")
        }
    }

    fn wid(name: &str) -> WorktreeId {
        let dir = std::env::temp_dir()
            .join(format!("kova-103-mdl-ids-{}", std::process::id()))
            .join(name);
        drop(std::fs::create_dir_all(&dir));
        if let Ok(id) = WorktreeId::from_root(&dir, &test_paths()) {
            id
        } else {
            unreachable!("temp dir worktree id should resolve")
        }
    }

    fn key(wt: &str) -> WorktreeContextKey {
        WorktreeContextKey::new(pid("proj-1"), wid(wt))
    }

    fn snapshot(
        id: &str,
        wt: &str,
        kind: SessionKind,
        lifecycle: SessionLifecycle,
    ) -> SessionSnapshot {
        SessionSnapshot {
            binding: SessionBinding {
                session_id: SessionId::new(id),
                project_id: pid("proj-1"),
                worktree_id: wid(wt),
                worktree_root: PathBuf::from(format!("/tmp/{wt}")),
                expected_cwd: PathBuf::from(format!("/tmp/{wt}")),
                kind,
                name: None,
                terminal: QualifiedTerminalRef {
                    core: CoreIdentity {
                        machine: None,
                        core_id: "local".to_owned(),
                        generation: 1,
                    },
                    address: format!("t-{id}"),
                },
                spawn_pending: false,
                first_message_unconfirmed: false,
            },
            lifecycle,
            availability: SessionAvailability::Live,
            output_len: 0,
            pending_draft: None,
        }
    }

    fn claude_kind() -> SessionKind {
        SessionKind::Agent(AgentProviderSpec {
            provider: AgentProviderKind::Claude,
            template: Some("claude".to_owned()),
            argv: vec!["claude".to_owned()],
            initial_task: None,
            verified_template: true,
        })
    }

    #[test]
    fn menu_contains_only_claude_codex_gemini_shell_and_no_run_test_debug() {
        let labels: Vec<&str> = MiniHerdrLaunchItem::ALL
            .iter()
            .map(|item| item.label())
            .collect();
        assert_eq!(labels, vec!["Claude", "Codex", "Gemini", "Shell"]);
        for label in labels {
            assert_ne!(label, "Run");
            assert_ne!(label, "Test");
            assert_ne!(label, "Debug");
        }
        let tab_labels: Vec<&str> = MiniHerdrTabKind::ALL
            .iter()
            .map(|tab| tab.label())
            .collect();
        assert_eq!(tab_labels, vec!["Agent", "Shell"]);
    }

    #[test]
    fn preserves_tabs_split_scroll_and_ansi_output_per_worktree() {
        let mut model = MiniHerdrPanelModel::new();
        let wt_a = key("wt-a");
        let wt_b = key("wt-b");

        model.set_active_worktree(wt_a.clone());
        model.ingest_sessions(
            &wt_a,
            &[
                snapshot("s-a1", "wt-a", claude_kind(), SessionLifecycle::Working),
                snapshot("s-a2", "wt-a", SessionKind::Shell, SessionLifecycle::Idle),
            ],
        );
        model.apply_session_output(
            &wt_a,
            &SessionId::new("s-a1"),
            "\x1b[32mline0\x1b[0m\nline1\nline2\nline3",
        );
        model.set_split_mode(MiniHerdrSplitMode::Horizontal);
        model.set_pane_scroll(MiniHerdrPaneId::Primary, 1, false);
        model.select_tab(MiniHerdrTabKind::Shell);

        // Switch to worktree B and verify clean separate state.
        model.set_active_worktree(wt_b.clone());
        model.ingest_sessions(
            &wt_b,
            &[snapshot(
                "s-b1",
                "wt-b",
                claude_kind(),
                SessionLifecycle::Idle,
            )],
        );
        model.apply_session_output(&wt_b, &SessionId::new("s-b1"), "worktree-b-only");
        assert_eq!(
            model.active_state().map(|s| s.split_mode),
            Some(MiniHerdrSplitMode::Single)
        );
        assert_eq!(
            model.active_state().map(|s| s.active_tab),
            Some(MiniHerdrTabKind::Agent)
        );

        // Background output arriving for worktree A while viewing B is retained.
        model.append_session_output(&wt_a, &SessionId::new("s-a1"), "\nline4");

        // Switch back to worktree A: tab, split, scroll, and output all persist!
        model.set_active_worktree(wt_a.clone());
        let state_a = model.active_state();
        assert!(state_a.is_some());
        if let Some(state_a) = state_a {
            assert_eq!(state_a.active_tab, MiniHerdrTabKind::Shell);
            assert_eq!(state_a.split_mode, MiniHerdrSplitMode::Horizontal);
            assert_eq!(state_a.primary_pane.scroll_offset, 1);
            assert!(!state_a.primary_pane.follow_tail);
            let s_a1 = state_a.sessions.get(&SessionId::new("s-a1"));
            assert!(s_a1.is_some());
            if let Some(s_a1) = s_a1 {
                assert_eq!(s_a1.parsed_lines.len(), 5);
                assert_eq!(s_a1.parsed_lines[0].plain, "line0");
                assert_eq!(s_a1.parsed_lines[4].plain, "line4");
            }
        }
    }

    #[test]
    fn blocked_action_requires_explicit_y_or_n_decision() {
        let mut model = MiniHerdrPanelModel::new();
        let wt_a = key("wt-a");
        model.set_active_worktree(wt_a.clone());
        model.ingest_sessions(
            &wt_a,
            &[snapshot(
                "s-a1",
                "wt-a",
                claude_kind(),
                SessionLifecycle::Blocked {
                    kind: Some(BlockedKind::Permission),
                    summary: Some("Run cargo test?".to_owned()),
                },
            )],
        );

        let cmd = model.respond_blocked(&SessionId::new("s-a1"), BlockedDecision::Approve);
        assert_eq!(
            cmd,
            Some(MiniHerdrHostCommand::RespondBlocked {
                project_id: pid("proj-1"),
                worktree_id: wid("wt-a"),
                session_id: SessionId::new("s-a1"),
                decision: BlockedDecision::Approve,
            })
        );
    }
}
