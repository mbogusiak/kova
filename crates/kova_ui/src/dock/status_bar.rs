//! Single-row 26 px status bar state, context-scoped indicators, and Vim mode badge formatting
//! (`KOVA-007`, `KOVA-112`, `KOVA-113`).
//!
//! All state models here are pure headless Rust structures so context switching, stale-update
//! rejection, port/LSP separation, and non-alarming worktree colors can be verified without GPUI.

use std::path::PathBuf;

use kova_core::vim::{VimMode, VimStatus};
use kova_core::{PortLifecycleState, ProjectId, WorktreeContextKey, WorktreePortBadge};
use kova_theme::{RgbaColor, WorktreeTokens};

use crate::dock::layout::FocusedRegion;
use crate::dock::project_rail::ProjectHealthStatus;
use crate::dock::project_tree::format_tilde_path;
use crate::dock::split::PaneId;
use crate::shell::WorktreeAccentSlot;

/// Modal Vim mode badge displayed on the left of the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VimModeBadge {
    /// Vim mode disabled (`JetBrains` / `EDIT` pill).
    Off,
    /// `NORMAL` mode.
    Normal,
    /// `INSERT` mode.
    Insert,
    /// `VISUAL` character-wise mode.
    Visual,
    /// `V-LINE` line-wise mode.
    VisualLine,
    /// `V-BLOCK` block-wise mode.
    VisualBlock,
    /// Operator-pending mode.
    OperatorPending,
    /// Command-line (`:`) mode.
    CommandLine,
}

impl VimModeBadge {
    /// Returns the pill text for the status bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "EDIT",
            Self::Normal => "NORMAL",
            Self::Insert => "INSERT",
            Self::Visual => "VISUAL",
            Self::VisualLine => "V-LINE",
            Self::VisualBlock => "V-BLOCK",
            Self::OperatorPending => "OP",
            Self::CommandLine => "COMMAND",
        }
    }
}

impl From<VimMode> for VimModeBadge {
    fn from(mode: VimMode) -> Self {
        match mode {
            VimMode::Normal => Self::Normal,
            VimMode::Insert => Self::Insert,
            VimMode::Visual => Self::Visual,
            VimMode::VisualLine => Self::VisualLine,
        }
    }
}

impl VimModeBadge {
    /// Builds the badge from an optional `kova_core` [`VimStatus`] (`None` = Vim disabled).
    ///
    /// A non-empty pending sequence in `Normal` mode is shown as operator-pending.
    #[must_use]
    pub fn from_status(status: Option<&VimStatus>) -> Self {
        match status {
            None => Self::Off,
            Some(status) if status.mode == VimMode::Normal && !status.pending.is_empty() => {
                if status.pending.starts_with(':') {
                    Self::CommandLine
                } else {
                    Self::OperatorPending
                }
            }
            Some(status) => status.mode.into(),
        }
    }

    /// Returns the pill colour variant name from the design tokens.
    #[must_use]
    pub const fn variant(self) -> BadgeVariant {
        match self {
            Self::Off => BadgeVariant::Muted,
            Self::Normal | Self::OperatorPending => BadgeVariant::Accent,
            Self::Insert => BadgeVariant::Success,
            Self::Visual | Self::VisualLine | Self::VisualBlock => BadgeVariant::Warning,
            Self::CommandLine => BadgeVariant::Primary,
        }
    }
}

/// Colour variant of a status bar pill (`KOVA-007` design tokens).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BadgeVariant {
    /// Muted (Vim disabled / inactive indicator).
    Muted,
    /// Accent (`NORMAL` / working): `bg #1A365D`, `border #38BDF8`, `fg #BAE6FD`.
    Accent,
    /// Green (`INSERT` / ready / listening): `bg #1B2E22`, `border #4ADE80`, `fg #98E08D`.
    Success,
    /// Warning (`VISUAL` / port mismatch): `bg #422F10`, `border #CA8A04`, `fg #FDE68A`.
    Warning,
    /// Primary (`COMMAND`).
    Primary,
    /// Error (LSP or project failure): `bg #3B181B`, `border #E05252`, `fg #FCA5A5`.
    Error,
}

impl BadgeVariant {
    /// Returns `(background, border, foreground)` as `0xRRGGBB` colours.
    #[must_use]
    pub const fn colors_rgb(self) -> (u32, u32, u32) {
        match self {
            Self::Muted => (0x0015_1A23, 0x0026_2E3E, 0x0082_91A8),
            Self::Accent => (0x001A_365D, 0x0038_BDF8, 0x00BA_E6FD),
            Self::Success => (0x001B_2E22, 0x004A_DE80, 0x0098_E08D),
            Self::Warning => (0x0042_2F10, 0x00CA_8A04, 0x00FD_E68A),
            Self::Primary => (0x0016_2B4A, 0x0058_A6FF, 0x00E6_EDF6),
            Self::Error => (0x003B_181B, 0x00E0_5252, 0x00FC_A5A5),
        }
    }
}

/// Real LSP lifecycle state displayed on the status bar (`KOVA-113`).
///
/// Strictly distinct from document save status (`file_save_status`): a clean saved file never
/// implies [`Self::Ready`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LspStatusIndicator {
    /// No language server is attached or configured for the active project/worktree.
    #[default]
    None,
    /// Language server process is stopped.
    Stopped,
    /// Language server process is starting.
    Starting,
    /// `initialize` handshake is in progress.
    Initializing,
    /// Server is importing or indexing the project.
    Indexing,
    /// Server reported `ServiceReady` / `Ready`.
    Ready,
    /// Graceful shutdown is in progress.
    ShuttingDown,
    /// Server was hibernated to free RAM (`KOVA-112`).
    Hibernated,
    /// Language server encountered an unrecoverable failure.
    Failed(String),
}

impl LspStatusIndicator {
    /// Concise status suffix for the status bar.
    #[must_use]
    pub const fn short_label(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Initializing => "initializing",
            Self::Indexing => "indexing",
            Self::Ready => "ready",
            Self::ShuttingDown => "stopping",
            Self::Hibernated => "sleeping",
            Self::Failed(_) => "error",
        }
    }

    /// Returns `true` **only** when the language server itself is in [`Self::Ready`].
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// Returns the failure reason when in [`Self::Failed`].
    #[must_use]
    pub fn error_reason(&self) -> Option<&str> {
        match self {
            Self::Failed(reason) => Some(reason.as_str()),
            _ => None,
        }
    }

    /// Semantic badge colour variant for this lifecycle state.
    #[must_use]
    pub const fn badge_variant(&self) -> BadgeVariant {
        match self {
            Self::Ready => BadgeVariant::Success,
            Self::Starting | Self::Initializing | Self::Indexing => BadgeVariant::Accent,
            Self::Failed(_) => BadgeVariant::Error,
            Self::None | Self::Stopped | Self::ShuttingDown | Self::Hibernated => {
                BadgeVariant::Muted
            }
        }
    }
}

/// Language-server status snapshot bound to the active worktree (`KOVA-113`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LspStatusState {
    /// Real LSP lifecycle state.
    pub state: LspStatusIndicator,
    /// Optional language server identifier (e.g. `"jdt.ls"`, `"tsserver"`, `"dart"`).
    pub server_name: Option<String>,
}

impl LspStatusState {
    /// No language server attached.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            state: LspStatusIndicator::None,
            server_name: None,
        }
    }

    /// Creates a status snapshot for `state` and optional `server_name`.
    #[must_use]
    pub fn new(state: LspStatusIndicator, server_name: Option<String>) -> Self {
        Self { state, server_name }
    }

    /// Convenience constructor for [`LspStatusIndicator::Ready`].
    #[must_use]
    pub fn ready(server_name: impl Into<String>) -> Self {
        Self {
            state: LspStatusIndicator::Ready,
            server_name: Some(server_name.into()),
        }
    }

    /// Convenience constructor for [`LspStatusIndicator::Hibernated`].
    #[must_use]
    pub fn hibernated(server_name: Option<String>) -> Self {
        Self {
            state: LspStatusIndicator::Hibernated,
            server_name,
        }
    }

    /// Convenience constructor for [`LspStatusIndicator::Failed`].
    #[must_use]
    pub fn failed(server_name: Option<String>, reason: impl Into<String>) -> Self {
        Self {
            state: LspStatusIndicator::Failed(reason.into()),
            server_name,
        }
    }

    /// Returns `true` only when the LSP lifecycle state is [`LspStatusIndicator::Ready`].
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        self.state.is_ready()
    }

    /// Formats the status bar label (e.g. `"LSP: none"`, `"LSP (jdt.ls): ready"`,
    /// `"LSP (tsserver): indexing"`, `"LSP: sleeping"`, `"LSP: error"`).
    #[must_use]
    pub fn format_label(&self) -> String {
        let suffix = self.state.short_label();
        match self.server_name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() && !matches!(self.state, LspStatusIndicator::None) => {
                format!("LSP ({name}): {suffix}")
            }
            _ => format!("LSP: {suffix}"),
        }
    }
}

/// Confirmed vs. unconfirmed port state for the active worktree (`KOVA-105`, `KOVA-113`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum StatusBarPortState {
    /// No run service or port reservation exists for the active worktree.
    #[default]
    None,
    /// Port/offset is reserved while the process is starting; listener is not yet confirmed.
    Reserved {
        /// Optional configured port (`base_port + configured_offset`).
        configured_port: Option<u16>,
        /// Configured worktree port offset.
        configured_offset: u16,
    },
    /// Listener has been confirmed active by output parsing or TCP probing.
    Listening {
        /// Confirmed listening port.
        port: u16,
        /// Optional configured target port.
        configured_port: Option<u16>,
        /// Openable localhost URL, when available.
        open_url: Option<String>,
    },
    /// Previous process exited and released its port reservation.
    Exited {
        /// Process exit code, if known.
        exit_code: Option<i32>,
    },
}

impl StatusBarPortState {
    /// Derives the status-bar port state from an optional [`WorktreePortBadge`].
    #[must_use]
    pub fn from_badge(badge: Option<&WorktreePortBadge>) -> Self {
        let Some(badge) = badge else {
            return Self::None;
        };
        match &badge.state {
            PortLifecycleState::Reserved => Self::Reserved {
                configured_port: badge.configured_port,
                configured_offset: badge.configured_offset,
            },
            PortLifecycleState::Listening { endpoint } => Self::Listening {
                port: endpoint.port,
                configured_port: badge.configured_port,
                open_url: badge.open_url.clone(),
            },
            PortLifecycleState::Exited { exit_code } => Self::Exited {
                exit_code: *exit_code,
            },
        }
    }

    /// Returns the confirmed listening port **only** when in [`Self::Listening`].
    #[must_use]
    pub const fn confirmed_port(&self) -> Option<u16> {
        match self {
            Self::Listening { port, .. } => Some(*port),
            Self::None | Self::Reserved { .. } | Self::Exited { .. } => None,
        }
    }

    /// Returns `true` only when a listener is confirmed active.
    #[must_use]
    pub const fn is_listening(&self) -> bool {
        matches!(self, Self::Listening { .. })
    }

    /// Returns the openable URL **only** when a listener is confirmed active.
    #[must_use]
    pub fn open_url(&self) -> Option<&str> {
        match self {
            Self::Listening { open_url, .. } => open_url.as_deref(),
            Self::None | Self::Reserved { .. } | Self::Exited { .. } => None,
        }
    }

    /// Formats a distinct, readable label for every state (including no port).
    #[must_use]
    pub fn format_label(&self) -> String {
        match self {
            Self::None => "Port: none".to_owned(),
            Self::Reserved {
                configured_port: Some(port),
                ..
            } => format!("Port: :{port} (starting)"),
            Self::Reserved {
                configured_port: None,
                configured_offset,
            } => format!("Port: +{configured_offset} (starting)"),
            Self::Listening {
                port,
                configured_port: Some(cfg),
                ..
            } if cfg != port => format!("Port: :{port} (cfg :{cfg})"),
            Self::Listening { port, .. } => format!("Port: :{port}"),
            Self::Exited { .. } => "Port: stopped".to_owned(),
        }
    }

    /// Semantic badge colour variant for this port state.
    #[must_use]
    pub const fn badge_variant(&self) -> BadgeVariant {
        match self {
            Self::Listening {
                port,
                configured_port: Some(cfg),
                ..
            } if *cfg != *port => BadgeVariant::Warning,
            Self::Listening { .. } => BadgeVariant::Success,
            Self::Reserved { .. } => BadgeVariant::Accent,
            Self::None | Self::Exited { .. } => BadgeVariant::Muted,
        }
    }
}

/// Status of the `Pull main` quick action on the status bar (`KOVA-113`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PullMainState {
    /// Ready to pull.
    #[default]
    Idle,
    /// `git pull --ff-only` is currently running in the background.
    Pulling,
    /// Last pull succeeded with a short summary.
    Succeeded(String),
    /// Last pull failed with a redacted error summary.
    Failed(String),
}

impl PullMainState {
    /// Compact label displayed on the `Pull main` status-bar action button.
    #[must_use]
    pub const fn button_label(&self) -> &'static str {
        match self {
            Self::Idle | Self::Succeeded(_) | Self::Failed(_) => "Pull main",
            Self::Pulling => "Pulling…",
        }
    }

    /// Optional status detail message from the last completed pull attempt.
    #[must_use]
    pub fn detail_message(&self) -> Option<&str> {
        match self {
            Self::Idle | Self::Pulling => None,
            Self::Succeeded(msg) | Self::Failed(msg) => Some(msg.as_str()),
        }
    }
}

/// Complete per-`(ProjectId, WorktreeId)` snapshot applied atomically to [`StatusBarState`]
/// (`KOVA-113`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusBarContextSnapshot {
    /// Active `(ProjectId, WorktreeId)` identity.
    pub context: WorktreeContextKey,
    /// Physical filesystem root of the active worktree.
    pub worktree_path: PathBuf,
    /// Non-alarming cool accent slot for the active worktree.
    pub worktree_slot: WorktreeAccentSlot,
    /// Active Git branch label.
    pub git_branch: String,
    /// Lifecycle health of the owning project (`Active`, `Hibernated`, `Error`, ...).
    pub project_health: ProjectHealthStatus,
    /// Confirmed or unconfirmed port state for this worktree.
    pub port_state: StatusBarPortState,
    /// Real LSP lifecycle state for this worktree.
    pub lsp_status: LspStatusState,
    /// Resident memory of the owning project in MiB (`None` when hibernated / 0 MiB).
    pub active_project_ram_mb: Option<u64>,
    /// Total number of background hibernated projects across the workspace.
    pub sleeping_projects: usize,
    /// Optional `config.toml` / `settings.toml` path opened by the `config.toml` action.
    pub config_toml_path: Option<PathBuf>,
}

/// Snapshot of all metrics, context indicators, and badges rendered in the 26 px status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusBarState {
    /// Active `(ProjectId, WorktreeId)` identity bound to every context-scoped field below.
    pub context: Option<WorktreeContextKey>,
    /// Physical worktree root path shown on the left side of the status bar.
    pub worktree_path: Option<PathBuf>,
    /// Stable cool accent slot for the active worktree indicator (`KOVA-095`).
    pub worktree_slot: WorktreeAccentSlot,
    /// Health / lifecycle status of the active project (`Active`, `Hibernated`, `Error`, ...).
    pub project_health: ProjectHealthStatus,
    /// State of the `Pull main` action for the active worktree.
    pub pull_main_state: PullMainState,
    /// Confirmed or unconfirmed port state for the active worktree.
    pub port_state: StatusBarPortState,
    /// Real LSP lifecycle state (strictly separate from `file_save_status`).
    pub lsp_status: LspStatusState,
    /// Active document save status (e.g. `"Ready"`, `"Saving…"`, `"Saved"`), never conflated with
    /// [`Self::lsp_status`].
    pub file_save_status: String,
    /// Resident memory of the active project in MiB (`None` when 0 / hibernated / unknown).
    pub active_project_ram_mb: Option<u64>,
    /// Path to `config.toml` / `settings.toml` for the `config.toml` status-bar action.
    pub config_toml_path: Option<PathBuf>,
    /// Active Vim mode badge.
    pub vim_mode: VimModeBadge,
    /// Pending Vim key sequence (e.g. `"d2"`).
    pub vim_sequence: String,
    /// Active Git branch label (e.g. `"main*"`).
    pub git_branch: String,
    /// Active file name (e.g. `"OrderApp.java"`).
    pub active_file: String,
    /// Currently focused island.
    pub focused_region: FocusedRegion,
    /// 1-based cursor line.
    pub cursor_line: usize,
    /// 1-based cursor column.
    pub cursor_col: usize,
    /// Number of active cursors (`1` for single cursor).
    pub cursor_count: usize,
    /// Indentation and encoding label.
    pub indent_label: String,
    /// Active language label from `kova_syntax`.
    pub language_label: String,
    /// Refresh rate label (`"● 120 FPS"`).
    pub fps_label: String,
    /// Number of background projects currently hibernated (`KOVA-112`).
    pub sleeping_projects: usize,
}

impl Default for StatusBarState {
    fn default() -> Self {
        Self {
            context: None,
            worktree_path: None,
            worktree_slot: WorktreeAccentSlot::Main,
            project_health: ProjectHealthStatus::Active,
            pull_main_state: PullMainState::Idle,
            port_state: StatusBarPortState::None,
            lsp_status: LspStatusState::none(),
            file_save_status: "Ready".to_owned(),
            active_project_ram_mb: None,
            config_toml_path: None,
            vim_mode: VimModeBadge::Normal,
            vim_sequence: String::new(),
            git_branch: "main".to_owned(),
            active_file: "OrderApp.java".to_owned(),
            focused_region: FocusedRegion::EditorPane(PaneId(1)),
            cursor_line: 1,
            cursor_col: 1,
            cursor_count: 1,
            indent_label: "Spaces: 4 · UTF-8".to_owned(),
            language_label: "Java".to_owned(),
            fps_label: "● 120 FPS".to_owned(),
            sleeping_projects: 0,
        }
    }
}

impl StatusBarState {
    /// Atomically replaces all context-bound status bar fields from `snapshot`, ensuring zero
    /// stale data survives from the previous `(ProjectId, WorktreeId)` context.
    pub fn switch_context(&mut self, snapshot: StatusBarContextSnapshot) {
        self.context = Some(snapshot.context);
        self.worktree_path = Some(snapshot.worktree_path);
        self.worktree_slot = snapshot.worktree_slot;
        self.git_branch = snapshot.git_branch;
        self.project_health = snapshot.project_health;
        self.pull_main_state = PullMainState::Idle;
        self.port_state = snapshot.port_state;
        self.lsp_status = snapshot.lsp_status;
        self.active_project_ram_mb = snapshot.active_project_ram_mb;
        self.sleeping_projects = snapshot.sleeping_projects;
        self.config_toml_path = snapshot.config_toml_path;
    }

    /// Atomically resets context-scoped indicators for a newly activated `(ProjectId, WorktreeId)`
    /// before async port/LSP/lifecycle refreshes arrive.
    pub fn reset_for_context(
        &mut self,
        context: WorktreeContextKey,
        worktree_path: PathBuf,
        worktree_slot: WorktreeAccentSlot,
        git_branch: String,
    ) {
        self.context = Some(context);
        self.worktree_path = Some(worktree_path);
        self.worktree_slot = worktree_slot;
        self.git_branch = git_branch;
        self.project_health = ProjectHealthStatus::Active;
        self.pull_main_state = PullMainState::Idle;
        self.port_state = StatusBarPortState::None;
        self.lsp_status = LspStatusState::none();
        self.active_project_ram_mb = None;
    }

    /// Returns `true` when this status bar is currently bound to `context`.
    #[must_use]
    pub fn matches_context(&self, context: &WorktreeContextKey) -> bool {
        self.context.as_ref() == Some(context)
    }

    /// Returns `true` when this status bar is currently bound to `project_id`.
    #[must_use]
    pub fn matches_project(&self, project_id: &ProjectId) -> bool {
        self.context
            .as_ref()
            .is_some_and(|ctx| &ctx.project_id == project_id)
    }

    /// Applies a port badge update **only** if `context` matches the active `(ProjectId, WorktreeId)`.
    /// Returns `true` if applied, or `false` when rejected as stale.
    pub fn apply_port_badge_for_context(
        &mut self,
        context: &WorktreeContextKey,
        badge: Option<&WorktreePortBadge>,
    ) -> bool {
        if !self.matches_context(context) {
            return false;
        }
        self.port_state = StatusBarPortState::from_badge(badge);
        true
    }

    /// Applies an LSP lifecycle update **only** if `context` matches the active
    /// `(ProjectId, WorktreeId)`. Returns `true` if applied, or `false` when rejected as stale.
    pub fn apply_lsp_status_for_context(
        &mut self,
        context: &WorktreeContextKey,
        lsp: LspStatusState,
    ) -> bool {
        if !self.matches_context(context) {
            return false;
        }
        self.lsp_status = lsp;
        true
    }

    /// Applies a `Pull main` state update **only** if `context` matches the active
    /// `(ProjectId, WorktreeId)`. Returns `true` if applied, or `false` when rejected as stale.
    pub fn apply_pull_main_for_context(
        &mut self,
        context: &WorktreeContextKey,
        state: PullMainState,
    ) -> bool {
        if !self.matches_context(context) {
            return false;
        }
        self.pull_main_state = state;
        true
    }

    /// Applies project health, RAM (MiB), and workspace sleeping count **only** if `project_id`
    /// matches the active project. Returns `true` if applied, or `false` when rejected as stale.
    pub fn apply_project_health_and_ram_for_project(
        &mut self,
        project_id: &ProjectId,
        health: ProjectHealthStatus,
        ram_mb: Option<u64>,
        sleeping_projects: usize,
    ) -> bool {
        if !self.matches_project(project_id) {
            return false;
        }
        self.project_health = health;
        self.active_project_ram_mb = ram_mb;
        self.sleeping_projects = sleeping_projects;
        true
    }

    /// Returns `true` **only** when the active worktree's LSP is in [`LspStatusIndicator::Ready`].
    ///
    /// Never returns `true` merely because [`Self::file_save_status`] is `"Ready"`.
    #[must_use]
    pub const fn is_lsp_ready(&self) -> bool {
        self.lsp_status.is_ready()
    }

    /// Resolves the active worktree indicator color strictly through the non-alarming
    /// [`WorktreeTokens`] cool palette (`KOVA-095`).
    #[must_use]
    pub const fn worktree_indicator_color(&self, tokens: &WorktreeTokens) -> RgbaColor {
        self.worktree_slot.color(tokens)
    }

    /// Formats the physical worktree root path for display (`~`-abbreviated when under `$HOME`).
    #[must_use]
    pub fn format_worktree_path(&self) -> Option<String> {
        self.worktree_path.as_deref().map(format_tilde_path)
    }

    /// Formats the port indicator label (distinguishing confirmed port vs. starting vs. no port).
    #[must_use]
    pub fn format_port_label(&self) -> String {
        self.port_state.format_label()
    }

    /// Formats the real LSP lifecycle label (distinct from file-save status).
    #[must_use]
    pub fn format_lsp_label(&self) -> String {
        self.lsp_status.format_label()
    }

    /// Formats the file-save status label so `"Ready"` is clearly labelled as `"File: Ready"` and
    /// never confused with `"LSP: ready"`.
    #[must_use]
    pub fn format_file_save_label(&self) -> String {
        if self.file_save_status == "Ready" {
            "File: Ready".to_owned()
        } else {
            self.file_save_status.clone()
        }
    }

    /// Formats the cursor position label (e.g. `"Ln 8, Col 14"` or `"Ln 8, Col 14 · 3 cursors"`).
    #[must_use]
    pub fn format_cursor_position(&self) -> String {
        if self.cursor_count > 1 {
            format!(
                "Ln {}, Col {} · {} cursors",
                self.cursor_line, self.cursor_col, self.cursor_count
            )
        } else {
            format!("Ln {}, Col {}", self.cursor_line, self.cursor_col)
        }
    }

    /// Formats the active project RAM label (e.g. `"RAM 352 MB"` or `"RAM 0 MB"`).
    #[must_use]
    pub fn format_ram_label(&self) -> String {
        let mb = self.active_project_ram_mb.unwrap_or(0);
        format!("RAM {mb} MB")
    }

    /// Formats the combined RAM and sleeping-project label (e.g. `"RAM 352 MB · 2 sleeping"`,
    /// `"RAM 0 MB · 1 sleeping"`, or `"RAM 128 MB"` when no projects are sleeping).
    #[must_use]
    pub fn format_ram_and_sleeping_label(&self) -> String {
        let ram = self.format_ram_label();
        match self.format_sleeping_projects_label() {
            Some(sleeping) => format!("{ram} · {sleeping}"),
            None => ram,
        }
    }

    /// Formats the sleeping-project indicator for the status bar (`None` when `0`).
    #[must_use]
    pub fn format_sleeping_projects_label(&self) -> Option<String> {
        (self.sleeping_projects > 0).then(|| format!("{} sleeping", self.sleeping_projects))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_vim_badges_and_cursor_positions() {
        let mut status = StatusBarState {
            cursor_line: 8,
            cursor_col: 14,
            ..StatusBarState::default()
        };
        assert_eq!(status.vim_mode.label(), "NORMAL");
        assert_eq!(status.format_cursor_position(), "Ln 8, Col 14");

        status.cursor_count = 3;
        status.vim_mode = VimModeBadge::Visual;
        assert_eq!(status.vim_mode.label(), "VISUAL");
        assert_eq!(status.format_cursor_position(), "Ln 8, Col 14 · 3 cursors");
        assert_eq!(status.vim_mode.variant(), BadgeVariant::Warning);
        assert_eq!(status.format_sleeping_projects_label(), None);
        status.sleeping_projects = 2;
        assert_eq!(
            status.format_sleeping_projects_label().as_deref(),
            Some("2 sleeping")
        );
    }

    #[test]
    fn maps_kova_core_vim_status_to_badges() {
        assert_eq!(VimModeBadge::from_status(None), VimModeBadge::Off);
        let engine = kova_core::vim::VimEngine::new(kova_buffer::Buffer::from_text("x"));
        let status = engine.status_snapshot();
        assert_eq!(
            VimModeBadge::from_status(Some(&status)),
            VimModeBadge::Normal
        );
        assert_eq!(VimModeBadge::from(VimMode::Insert), VimModeBadge::Insert);
        assert_eq!(VimModeBadge::from(VimMode::VisualLine).label(), "V-LINE");
        assert_eq!(VimModeBadge::Insert.variant(), BadgeVariant::Success);
        assert_eq!(BadgeVariant::Accent.colors_rgb().1, 0x0038_BDF8);
    }
}
