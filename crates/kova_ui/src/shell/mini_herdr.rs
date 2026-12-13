//! GPUI right worktree terminal panel and Mini-Herdr model bridge for [`WorkspaceShell`]
//! (`KOVA-103`, `KOVA-120`).
//!
//! Renders the active worktree's real multi-tab PTY [`TerminalDock`](crate::terminal::TerminalDock)
//! strictly scoped to the active physical worktree root (`cwd = Some(worktree_root)`), while
//! preserving the [`MiniHerdrPanelModel`] host bridge for headless session/blocked-queue routing.

use gpui::{
    AnyElement, Context, InteractiveElement as _, IntoElement as _, MouseButton, MouseDownEvent,
    ParentElement as _, Styled as _, Window, div, px,
};
use kova_core::{WorktreeContextKey, project_display_name};
use kova_tools::herdr::{BlockedKind, SessionId, SessionLifecycle, SessionSnapshot};

use super::{Palette, WorkspaceShell};
use crate::dock::FocusedRegion;
use crate::document::StatusKind;
use crate::mini_herdr::{
    MentionContext, MiniHerdrHostCommand, MiniHerdrHostSink, MiniHerdrPanelModel,
    build_db_mention_sources, resolve_path_and_line_in_worktree,
};
use crate::terminal::TerminalPanelMode;

/// Minimum width of the right terminal panel in `Split` mode (`300 px`, `KOVA-122`).
pub(super) const RIGHT_TERMINAL_MIN_WIDTH_PX: f32 = 300.0;
/// Default width of the right terminal panel in `Split` mode (`480 px`, `KOVA-122`).
pub(super) const RIGHT_TERMINAL_DEFAULT_WIDTH_PX: f32 = 480.0;
/// Maximum share of viewport width allowed for the right terminal panel in `Split` mode (`70%`).
const RIGHT_TERMINAL_MAX_VIEWPORT_RATIO: f32 = 0.70;
/// Fallback upper bound before the first viewport size is measured.
const RIGHT_TERMINAL_FALLBACK_MAX_WIDTH_PX: f32 = 960.0;

impl WorkspaceShell {
    /// Returns a read-only reference to the per-worktree [`MiniHerdrPanelModel`].
    #[must_use]
    pub const fn mini_herdr(&self) -> &MiniHerdrPanelModel {
        &self.mini_herdr
    }

    /// Returns a mutable reference to the per-worktree [`MiniHerdrPanelModel`].
    pub const fn mini_herdr_mut(&mut self) -> &mut MiniHerdrPanelModel {
        &mut self.mini_herdr
    }

    /// Attaches the host sink receiving [`MiniHerdrHostCommand`] actions (`KOVA-103`).
    pub fn set_mini_herdr_host_sink(&mut self, sink: MiniHerdrHostSink) {
        self.mini_herdr_host_sink = Some(sink);
    }

    /// Returns the current 3-state display mode of the right terminal panel (`KOVA-122`).
    #[must_use]
    pub const fn terminal_panel_mode(&self) -> TerminalPanelMode {
        self.terminal_panel_state.mode()
    }

    /// Maximum allowed width for the right terminal panel in `Split` mode (`70%` of viewport).
    #[must_use]
    pub(super) fn right_terminal_max_width_px(&self) -> f32 {
        let viewport_w = self.viewport_px.0;
        if viewport_w > 0.0 {
            (viewport_w * RIGHT_TERMINAL_MAX_VIEWPORT_RATIO).max(RIGHT_TERMINAL_MIN_WIDTH_PX)
        } else {
            RIGHT_TERMINAL_FALLBACK_MAX_WIDTH_PX
        }
    }

    /// Clamped width of the right terminal panel in `Split` mode (`300 px ..= 70% viewport`).
    #[must_use]
    pub(super) fn clamped_right_terminal_width_px(&self) -> f32 {
        self.right_terminal_width_px.clamp(
            RIGHT_TERMINAL_MIN_WIDTH_PX,
            self.right_terminal_max_width_px(),
        )
    }

    /// Updates the right terminal panel width in `Split` mode, clamping to `300 px ..= 70% viewport`.
    pub(super) fn set_right_terminal_width(&mut self, width: f32) {
        if width.is_finite() {
            self.right_terminal_width_px = width.clamp(
                RIGHT_TERMINAL_MIN_WIDTH_PX,
                self.right_terminal_max_width_px(),
            );
        }
    }

    /// Synchronizes `mini_herdr` open state and every worktree [`TerminalDock`]'s `is_maximized`
    /// header glyph with `self.terminal_panel_state`.
    pub(super) fn sync_terminal_panel_state(&mut self, cx: &mut Context<'_, Self>) {
        let is_open = self.terminal_panel_state.is_open();
        let is_maximized = self.terminal_panel_state.is_maximized();
        self.mini_herdr.set_open(is_open);
        for (dock, _) in self.worktree_terminals.values() {
            dock.update(cx, |dock, cx| dock.set_maximized(is_maximized, cx));
        }
    }

    /// Toggles the right terminal panel between `Collapsed` and its last open mode (`Split` /
    /// `Maximized`), focusing the terminal when opening or the editor when collapsing (`KOVA-122`).
    pub fn toggle_right_terminal(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.terminal_panel_state.toggle_open();
        self.sync_terminal_panel_state(cx);
        if self.terminal_panel_state.is_open() {
            self.focus_dock(FocusedRegion::StructureDock, window, cx);
        } else {
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    /// Toggles the right terminal panel between `Split` and `Maximized` (`Collapsed` →
    /// `Maximized`), focusing the terminal when maximized (`KOVA-122`).
    pub fn toggle_maximize_right_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.terminal_panel_state.toggle_maximize();
        self.sync_terminal_panel_state(cx);
        if self.terminal_panel_state.is_maximized() {
            self.focus_dock(FocusedRegion::StructureDock, window, cx);
        }
        cx.notify();
    }

    /// Collapses the right terminal panel while keeping all worktree PTY sessions alive in the
    /// background, returning focus to the active editor (`KOVA-122`).
    pub fn minimize_right_terminal(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.terminal_panel_state.minimize();
        self.sync_terminal_panel_state(cx);
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    /// Automatically transitions a `Maximized` right terminal back to `Split` when a file is
    /// opened so the editor becomes immediately visible alongside the terminal (`KOVA-122`).
    pub fn unmaximize_terminal_for_editor(&mut self, cx: &mut Context<'_, Self>) {
        if self.terminal_panel_state.unmaximize_for_editor() {
            self.sync_terminal_panel_state(cx);
            cx.notify();
        }
    }

    /// Toggles visibility of the right terminal panel.
    pub fn toggle_mini_herdr(&mut self, cx: &mut Context<'_, Self>) {
        self.terminal_panel_state.toggle_open();
        self.sync_terminal_panel_state(cx);
        cx.notify();
    }

    /// Opens the right terminal panel.
    pub fn open_mini_herdr(&mut self, cx: &mut Context<'_, Self>) {
        self.terminal_panel_state.open();
        self.sync_terminal_panel_state(cx);
        cx.notify();
    }

    /// Opens the right panel and focuses `session_id` inside the active worktree.
    pub fn focus_mini_herdr_session(&mut self, session_id: &str, cx: &mut Context<'_, Self>) {
        self.terminal_panel_state.open();
        self.sync_terminal_panel_state(cx);
        let id = SessionId::new(session_id);
        let _ = self.mini_herdr.focus_session(&id);
        cx.notify();
    }

    /// Updates Mini-Herdr's cached `Agent`/`Shell` sessions for `key`.
    pub fn apply_mini_herdr_sessions(
        &mut self,
        key: &WorktreeContextKey,
        sessions: &[SessionSnapshot],
        cx: &mut Context<'_, Self>,
    ) {
        self.mini_herdr.ingest_sessions(key, sessions);
        cx.notify();
    }

    /// Updates retained ANSI output for `session_id` in `key` (active or background worktree).
    pub fn apply_mini_herdr_output(
        &mut self,
        key: &WorktreeContextKey,
        session_id: &SessionId,
        output: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.mini_herdr
            .apply_session_output(key, session_id, output);
        cx.notify();
    }

    /// Marks `session_id` in `key` as blocked, displaying the explicit human `Y`/`N` banner.
    pub fn mark_mini_herdr_blocked(
        &mut self,
        key: &WorktreeContextKey,
        session_id: &SessionId,
        kind: Option<BlockedKind>,
        summary: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        self.mini_herdr
            .mark_session_blocked(key, session_id, kind, summary);
        cx.notify();
    }

    /// Clears a session's blocked prompt banner after explicit human resolution.
    pub fn clear_mini_herdr_blocked(
        &mut self,
        key: &WorktreeContextKey,
        session_id: &SessionId,
        next_lifecycle: SessionLifecycle,
        cx: &mut Context<'_, Self>,
    ) {
        self.mini_herdr
            .clear_session_blocked(key, session_id, next_lifecycle);
        cx.notify();
    }

    /// Builds an active-context [`MentionContext`] scoped strictly to the active worktree's files
    /// and the active project's visible database sources.
    #[must_use]
    pub fn build_active_mention_context(&self) -> Option<MentionContext> {
        let key = self.active_worktree.clone()?;
        let root = self.project.root_owned()?;
        let project_name = project_display_name(&root);
        let worktree_branch = self
            .worktree_bar
            .items()
            .iter()
            .find(|item| item.worktree_id == key.worktree_id)
            .map_or_else(
                || key.worktree_id.as_str().to_owned(),
                |item| item.branch.clone(),
            );
        let files = self
            .project_tree
            .file_paths()
            .map(|path| {
                path.strip_prefix(&root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        let db_sources = build_db_mention_sources(&self.db_explorer);
        Some(MentionContext {
            worktree_key: key,
            project_name,
            worktree_branch,
            worktree_root: root,
            files,
            db_sources,
        })
    }

    /// Emits a [`MiniHerdrHostCommand`] to the attached host sink, if present.
    pub(super) fn emit_mini_herdr_command(&self, command: MiniHerdrHostCommand) {
        if let Some(sink) = &self.mini_herdr_host_sink {
            sink(command);
        }
    }

    /// Handles a clicked `File:line[:col]` link from Mini-Herdr output.
    ///
    /// Routes via `MiniHerdrHostSink` when attached (so `kova_app` verifies the physical worktree
    /// and focuses the matching window), or resolves strictly inside `self.project.root()` when
    /// running standalone.
    pub fn open_mini_herdr_file_link(
        &mut self,
        path: &str,
        line: usize,
        column: Option<usize>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(cmd) = self.mini_herdr.open_file_link(path, line, column)
            && self.mini_herdr_host_sink.is_some()
        {
            self.emit_mini_herdr_command(cmd);
            return;
        }
        let Some(key) = self.active_worktree.clone() else {
            return;
        };
        let Some(root) = self.project.root_owned() else {
            return;
        };
        match resolve_path_and_line_in_worktree(&key, &root, path, line, column) {
            Ok(resolved) => {
                let target_line = resolved.line.saturating_sub(1);
                let target_col = resolved.column.saturating_sub(1);
                self.open_path(
                    &resolved.absolute_path,
                    Some((target_line, target_col)),
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.set_notice(StatusKind::Error, err.to_string(), cx);
            }
        }
    }

    /// Renders the right worktree terminal panel when `Split` or `Maximized` (`KOVA-120`,
    /// `KOVA-122`).
    ///
    /// Hosts the active worktree's live multi-tab [`TerminalDock`](crate::terminal::TerminalDock)
    /// with its single-row 34px tab strip and maximize/minimize controls.
    pub(super) fn render_mini_herdr_panel(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<AnyElement> {
        let mode = self.terminal_panel_state.mode();
        if !mode.is_open() {
            return None;
        }

        let body = if let Some(dock) = self.active_worktree_terminal() {
            div()
                .flex_1()
                .min_h(px(0.0))
                .min_w(px(0.0))
                .overflow_hidden()
                .bg(p.input)
                .font_family("JetBrains Mono")
                .text_size(px(12.0))
                .child(dock.clone())
        } else {
            div()
                .flex_1()
                .min_h(px(0.0))
                .min_w(px(0.0))
                .overflow_hidden()
                .bg(p.input)
                .flex()
                .items_center()
                .justify_center()
                .px(px(12.0))
                .text_size(px(11.5))
                .text_color(p.text_muted)
                .child("Open a project to start a terminal")
        };

        let mut panel = self
            .island(FocusedRegion::StructureDock, p)
            .id("mini-herdr-right-panel")
            .h_full()
            .overflow_hidden()
            .bg(p.input)
            .relative()
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.focus_dock(FocusedRegion::StructureDock, window, cx);
                }),
            )
            .child(body);

        panel = match mode {
            TerminalPanelMode::Maximized => panel.flex_1().min_w(px(0.0)),
            TerminalPanelMode::Split => panel
                .w(px(self.clamped_right_terminal_width_px()))
                .flex_none(),
            TerminalPanelMode::Collapsed => return None,
        };

        Some(panel.into_any_element())
    }
}
