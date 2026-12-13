//! GPUI right worktree terminal panel and Mini-Herdr model bridge for [`WorkspaceShell`]
//! (`KOVA-103`, `KOVA-120`).
//!
//! Renders the active worktree's real multi-tab PTY [`TerminalDock`](crate::terminal::TerminalDock)
//! strictly scoped to the active physical worktree root (`cwd = Some(worktree_root)`), while
//! preserving the [`MiniHerdrPanelModel`] host bridge for headless session/blocked-queue routing.

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement as _,
    MouseButton, MouseDownEvent, ParentElement as _, StatefulInteractiveElement as _, Styled as _,
    Window, div, px,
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

/// Minimum width of the right terminal panel in logical pixels (`300 px`).
const MINI_HERDR_MIN_WIDTH_PX: f32 = 300.0;
/// Default width of the right terminal panel in logical pixels (`340 px`).
const MINI_HERDR_DEFAULT_WIDTH_PX: f32 = 340.0;
/// Maximum width of the right terminal panel in logical pixels (`440 px`).
const MINI_HERDR_MAX_WIDTH_PX: f32 = 440.0;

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

    /// Toggles visibility of the right terminal panel.
    pub fn toggle_mini_herdr(&mut self, cx: &mut Context<'_, Self>) {
        self.mini_herdr.toggle_open();
        cx.notify();
    }

    /// Opens the right terminal panel.
    pub fn open_mini_herdr(&mut self, cx: &mut Context<'_, Self>) {
        self.mini_herdr.set_open(true);
        cx.notify();
    }

    /// Opens the right panel and focuses `session_id` inside the active worktree.
    pub fn focus_mini_herdr_session(&mut self, session_id: &str, cx: &mut Context<'_, Self>) {
        self.mini_herdr.set_open(true);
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

    /// Returns a compact label identifying the active worktree (branch name or directory basename).
    fn active_worktree_terminal_label(&self) -> Option<String> {
        if let Some(key) = &self.active_worktree
            && let Some(item) = self
                .worktree_bar
                .items()
                .iter()
                .find(|item| item.worktree_id == key.worktree_id)
            && !item.branch.trim().is_empty()
        {
            return Some(item.branch.clone());
        }
        self.project.root().and_then(|root| {
            root.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
    }

    /// Renders the compact header bar of the right worktree terminal panel.
    fn render_right_terminal_header(
        worktree_label: Option<String>,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> gpui::Div {
        div()
            .h(px(28.0))
            .px(px(8.0))
            .flex_none()
            .bg(p.island)
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .min_w(px(0.0))
                    .flex_1()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("Terminal"),
                    )
                    .children(worktree_label.map(|label| {
                        div()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(3.0))
                            .bg(p.input)
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .child(label)
                    })),
            )
            .child(
                div()
                    .id("mini-herdr-close-btn")
                    .flex_none()
                    .w(px(20.0))
                    .h(px(20.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(p.text_muted)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover).text_color(p.text_primary))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.mini_herdr.set_open(false);
                        this.focus_active_editor(window, cx);
                        cx.notify();
                    }))
                    .child("×"),
            )
    }

    /// Renders the right worktree terminal panel when open (`KOVA-120`).
    ///
    /// Hosts the active worktree's live multi-tab [`TerminalDock`](crate::terminal::TerminalDock)
    /// directly inside the right island (`300..=440 px`).
    pub(super) fn render_mini_herdr_panel(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.mini_herdr.is_open() {
            return None;
        }
        let width = if self.dock_layout.right_width < MINI_HERDR_MIN_WIDTH_PX {
            MINI_HERDR_DEFAULT_WIDTH_PX
        } else {
            self.dock_layout
                .right_width
                .clamp(MINI_HERDR_MIN_WIDTH_PX, MINI_HERDR_MAX_WIDTH_PX)
        };
        let header =
            Self::render_right_terminal_header(self.active_worktree_terminal_label(), p, cx);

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

        let panel = self
            .island(FocusedRegion::StructureDock, p)
            .id("mini-herdr-right-panel")
            .w(px(width))
            .h_full()
            .flex_none()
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
            .child(header)
            .child(body);

        Some(panel.into_any_element())
    }
}
