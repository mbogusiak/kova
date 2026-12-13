//! GPUI right Mini-Herdr panel integration for [`WorkspaceShell`] (`KOVA-103`).
//!
//! Renders **only** worktree-scoped Herdr `Agent` and `Shell` sessions:
//! - `Agent` / `Shell` tabs and `Claude` / `Codex` / `Gemini` / `Shell` launch menu.
//! - UI-side split (`Single` / `Horizontal` / `Vertical`) with per-worktree scroll persistence.
//! - ANSI SGR styled output with clickable `File:line` links routed to the active physical worktree.
//! - Explicit human `Y` / `N` blocked prompt banner.
//! - Prompt composer with active-context `@project` / `@file` / `@db:source/table` completion.

use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement as _, IntoElement as _,
    MouseButton, MouseDownEvent, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use kova_core::{WorktreeContextKey, project_display_name};
use kova_tools::herdr::{BlockedKind, SessionId, SessionLifecycle, SessionSnapshot};

use super::{Palette, WorkspaceShell};
use crate::dock::FocusedRegion;
use crate::document::StatusKind;
use crate::mini_herdr::{
    AnsiLine, BlockedDecision, MentionContext, MiniHerdrHostCommand, MiniHerdrHostSink,
    MiniHerdrLaunchItem, MiniHerdrPaneId, MiniHerdrPanelModel, MiniHerdrSplitMode,
    MiniHerdrTabKind, MiniHerdrWorktreeState, build_db_mention_sources, detect_file_links,
    resolve_path_and_line_in_worktree,
};

/// Minimum width of the right Mini-Herdr panel in logical pixels (`300 px`).
const MINI_HERDR_MIN_WIDTH_PX: f32 = 300.0;
/// Default width of the right Mini-Herdr panel in logical pixels (`340 px`).
const MINI_HERDR_DEFAULT_WIDTH_PX: f32 = 340.0;
/// Maximum width of the right Mini-Herdr panel in logical pixels (`440 px`).
const MINI_HERDR_MAX_WIDTH_PX: f32 = 440.0;
/// Maximum number of visible ANSI lines rendered per pane slice.
const MINI_HERDR_VISIBLE_LINES: usize = 80;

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

    /// Toggles visibility of the right Mini-Herdr panel.
    pub fn toggle_mini_herdr(&mut self, cx: &mut Context<'_, Self>) {
        self.mini_herdr.toggle_open();
        cx.notify();
    }

    /// Opens the right Mini-Herdr panel.
    pub fn open_mini_herdr(&mut self, cx: &mut Context<'_, Self>) {
        self.mini_herdr.set_open(true);
        cx.notify();
    }

    /// Opens Mini-Herdr and focuses `session_id` inside the active worktree.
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

    /// Renders the right Mini-Herdr panel when open (`KOVA-103`).
    #[allow(
        clippy::too_many_lines,
        reason = "renders the cohesive Mini-Herdr right dock (header, panes, blocked banner, composer)"
    )]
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
        let state = self.mini_herdr.active_state();
        let terminal_bg = p.input;

        let island = self
            .island(FocusedRegion::StructureDock, p)
            .id("mini-herdr-right-panel")
            .w(px(width))
            .h_full()
            .flex_none()
            .overflow_hidden()
            .relative()
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.focus_dock(FocusedRegion::StructureDock, window, cx);
                }),
            );

        let header = Self::render_mini_herdr_header(state, p, cx);
        let body = if let Some(wt_state) = state {
            Self::render_mini_herdr_body(wt_state, p, cx)
                .bg(terminal_bg)
                .overflow_hidden()
        } else {
            div()
                .flex_1()
                .min_h(px(0.0))
                .min_w(px(0.0))
                .overflow_hidden()
                .bg(terminal_bg)
                .flex()
                .items_center()
                .justify_center()
                .px(px(12.0))
                .text_size(px(11.5))
                .text_color(p.text_muted)
                .child("Select a worktree to view Agent / Shell sessions")
        };

        let mut panel = island.child(header).child(body);
        if let Some(wt_state) = state {
            panel = panel.child(Self::render_mini_herdr_composer(wt_state, p, cx));
            if wt_state.launch_menu_open {
                panel = panel.child(Self::render_mini_herdr_launch_menu(p, cx));
            }
        }

        Some(panel.into_any_element())
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders the cohesive Mini-Herdr header strip (Agent/Shell tabs, launch trigger, split toggle, close)"
    )]
    fn render_mini_herdr_header(
        state: Option<&MiniHerdrWorktreeState>,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let active_tab = state.map_or(MiniHerdrTabKind::Agent, |s| s.active_tab);
        let split_mode = state.map_or(MiniHerdrSplitMode::Single, |s| s.split_mode);
        let launch_open = state.is_some_and(|s| s.launch_menu_open);

        let mut tabs = div().flex().items_center().gap(px(2.0));
        for tab in MiniHerdrTabKind::ALL {
            let selected = tab == active_tab;
            let mut btn = div()
                .id(SharedString::from(format!(
                    "mini-herdr-tab-{}",
                    tab.label()
                )))
                .h(px(22.0))
                .px(px(8.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .text_size(px(11.0))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    this.mini_herdr.select_tab(tab);
                    cx.notify();
                }))
                .child(tab.label());
            btn = if selected {
                btn.bg(p.tab_active)
                    .text_color(p.text_primary)
                    .font_weight(FontWeight::SEMIBOLD)
            } else {
                btn.text_color(p.text_muted)
                    .hover(|s| s.bg(p.hover).text_color(p.text_primary))
            };
            tabs = tabs.child(btn);
        }

        let add_btn = div()
            .id("mini-herdr-launch-menu-btn")
            .h(px(22.0))
            .px(px(7.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(if launch_open {
                p.border_focus
            } else {
                p.border_subtle
            })
            .bg(if launch_open { p.hover } else { p.input })
            .flex()
            .items_center()
            .text_size(px(11.0))
            .text_color(p.text_primary)
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.mini_herdr.toggle_launch_menu();
                cx.notify();
            }))
            .child("+ ▾");

        let split_btn = div()
            .id("mini-herdr-split-btn")
            .h(px(22.0))
            .px(px(6.0))
            .rounded(px(4.0))
            .flex()
            .items_center()
            .text_size(px(10.5))
            .text_color(if split_mode.is_split() {
                p.text_primary
            } else {
                p.text_muted
            })
            .bg(if split_mode.is_split() {
                p.tab_active
            } else {
                p.island
            })
            .cursor_pointer()
            .hover(|s| s.bg(p.hover).text_color(p.text_primary))
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.mini_herdr.cycle_split_mode();
                cx.notify();
            }))
            .child(split_mode.label());

        let close_btn = div()
            .id("mini-herdr-close-btn")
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
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.mini_herdr.set_open(false);
                cx.notify();
            }))
            .child("×");

        div()
            .h(px(32.0))
            .px(px(8.0))
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(tabs)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(add_btn)
                    .child(split_btn)
                    .child(close_btn),
            )
    }

    fn render_mini_herdr_launch_menu(p: Palette, cx: &Context<'_, Self>) -> gpui::Stateful<Div> {
        let mut menu = div()
            .id("mini-herdr-launch-menu")
            .absolute()
            .top(px(34.0))
            .right(px(8.0))
            .w(px(150.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(p.border_focus)
            .bg(p.island)
            .shadow_md()
            .flex()
            .flex_col();

        for item in MiniHerdrLaunchItem::ALL {
            menu = menu.child(
                div()
                    .id(SharedString::from(format!(
                        "mini-herdr-launch-{}",
                        item.label()
                    )))
                    .px(px(10.0))
                    .py(px(5.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(11.5))
                    .text_color(p.text_primary)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        if let Some(cmd) = this.mini_herdr.launch_item(item) {
                            this.emit_mini_herdr_command(cmd);
                        }
                        cx.notify();
                    }))
                    .child(div().text_color(p.text_muted).child(item.glyph()))
                    .child(item.label()),
            );
        }

        menu
    }

    fn render_mini_herdr_body(
        state: &MiniHerdrWorktreeState,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let primary = Self::render_mini_herdr_pane(state, MiniHerdrPaneId::Primary, p, cx);
        match state.split_mode {
            MiniHerdrSplitMode::Single => div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .child(primary),
            MiniHerdrSplitMode::Vertical => {
                let secondary =
                    Self::render_mini_herdr_pane(state, MiniHerdrPaneId::Secondary, p, cx);
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_col()
                    .child(primary)
                    .child(div().h(px(1.0)).w_full().bg(p.border_subtle))
                    .child(secondary)
            }
            MiniHerdrSplitMode::Horizontal => {
                let secondary =
                    Self::render_mini_herdr_pane(state, MiniHerdrPaneId::Secondary, p, cx);
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_row()
                    .child(primary)
                    .child(div().w(px(1.0)).h_full().bg(p.border_subtle))
                    .child(secondary)
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders one Mini-Herdr pane with header, blocked Y/N banner, and ANSI lines"
    )]
    fn render_mini_herdr_pane(
        state: &MiniHerdrWorktreeState,
        pane_id: MiniHerdrPaneId,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let pane_state = state.pane(pane_id);
        let is_focused = state.focused_pane == pane_id;
        let session = state.session_in_pane(pane_id);

        let pane_label = match pane_id {
            MiniHerdrPaneId::Primary => "primary",
            MiniHerdrPaneId::Secondary => "secondary",
        };

        let title = session.map_or_else(
            || format!("No {} session", state.active_tab.label()),
            |s| format!("{} {}", s.glyph(), s.title),
        );

        let pane_header = div()
            .h(px(24.0))
            .px(px(8.0))
            .bg(if is_focused { p.tab_active } else { p.island })
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(10.5))
            .text_color(p.text_secondary)
            .child(title)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(
                        div()
                            .id(SharedString::from(format!("mini-herdr-up-{pane_label}")))
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                this.mini_herdr.scroll_pane_by(pane_id, -5);
                                cx.notify();
                            }))
                            .child("↑"),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("mini-herdr-dn-{pane_label}")))
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                this.mini_herdr.scroll_pane_by(pane_id, 5);
                                cx.notify();
                            }))
                            .child("↓"),
                    ),
            );

        let mut container = div()
            .flex_1()
            .min_h(px(0.0))
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _window, cx| {
                    this.mini_herdr.focus_pane(pane_id);
                    cx.notify();
                }),
            )
            .child(pane_header);

        if let Some(view) = session {
            if let Some(blocked) = &view.blocked_prompt {
                let sid_yes = view.session_id.clone();
                let sid_no = view.session_id.clone();
                let banner = div()
                    .px(px(8.0))
                    .py(px(6.0))
                    .bg(p.hover)
                    .border_b_1()
                    .border_color(p.warning)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .min_w(px(0.0))
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.warning)
                                    .child(blocked.reason_badge.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.text_primary)
                                    .child(blocked.summary.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "mini-herdr-blocked-y-{pane_label}"
                                    )))
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(4.0))
                                    .bg(p.tab_active)
                                    .border_1()
                                    .border_color(p.run_icon)
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(p.active))
                                    .on_click(cx.listener(
                                        move |this, _: &ClickEvent, _window, cx| {
                                            if let Some(cmd) = this
                                                .mini_herdr
                                                .respond_blocked(&sid_yes, BlockedDecision::Approve)
                                            {
                                                this.emit_mini_herdr_command(cmd);
                                            }
                                            cx.notify();
                                        },
                                    ))
                                    .child(BlockedDecision::Approve.label()),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "mini-herdr-blocked-n-{pane_label}"
                                    )))
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(4.0))
                                    .bg(p.tab_active)
                                    .border_1()
                                    .border_color(p.error)
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(p.active))
                                    .on_click(cx.listener(
                                        move |this, _: &ClickEvent, _window, cx| {
                                            if let Some(cmd) = this
                                                .mini_herdr
                                                .respond_blocked(&sid_no, BlockedDecision::Deny)
                                            {
                                                this.emit_mini_herdr_command(cmd);
                                            }
                                            cx.notify();
                                        },
                                    ))
                                    .child(BlockedDecision::Deny.label()),
                            ),
                    );
                container = container.child(banner);
            }

            let start = pane_state
                .scroll_offset
                .min(view.parsed_lines.len().saturating_sub(1));
            let end = (start + MINI_HERDR_VISIBLE_LINES).min(view.parsed_lines.len());
            let mut output_box = div()
                .flex_1()
                .min_h(px(0.0))
                .px(px(8.0))
                .py(px(6.0))
                .overflow_hidden()
                .flex()
                .flex_col()
                .gap(px(2.0));

            for (offset, ansi_line) in view
                .parsed_lines
                .get(start..end)
                .unwrap_or_default()
                .iter()
                .enumerate()
            {
                output_box = output_box.child(Self::render_ansi_line(
                    pane_label,
                    start + offset,
                    ansi_line,
                    p,
                    cx,
                ));
            }
            container = container.child(output_box);
        } else {
            container = container.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(px(10.0))
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child("Use + to launch Claude, Codex, Gemini, or Shell"),
            );
        }

        container
    }

    fn render_ansi_line(
        pane_label: &str,
        line_idx: usize,
        ansi_line: &AnsiLine,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .text_size(px(11.5));

        let links = detect_file_links(&ansi_line.plain);
        if links.is_empty() {
            for span in &ansi_line.spans {
                let mut el = div().child(span.text.clone());
                if let Some(fg) = span.style.fg {
                    el = el.text_color(gpui::rgb(fg.to_rgb_u32()));
                } else {
                    el = el.text_color(p.text_primary);
                }
                if let Some(bg) = span.style.bg {
                    el = el.bg(gpui::rgb(bg.to_rgb_u32()));
                }
                if span.style.bold {
                    el = el.font_weight(FontWeight::BOLD);
                }
                row = row.child(el);
            }
            return row;
        }

        let mut cursor = 0usize;
        for (link_idx, link) in links.into_iter().enumerate() {
            if link.byte_range.start > cursor {
                row = row.child(
                    div()
                        .text_color(p.text_primary)
                        .child(ansi_line.plain[cursor..link.byte_range.start].to_owned()),
                );
            }
            let path = link.path_text.clone();
            let line_num = link.line;
            let col_num = link.column;
            row = row.child(
                div()
                    .id(SharedString::from(format!(
                        "mini-herdr-link-{pane_label}-{line_idx}-{link_idx}"
                    )))
                    .text_color(p.tab_indicator)
                    .underline()
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.open_mini_herdr_file_link(&path, line_num, col_num, window, cx);
                    }))
                    .child(link.raw),
            );
            cursor = link.byte_range.end;
        }
        if cursor < ansi_line.plain.len() {
            row = row.child(
                div()
                    .text_color(p.text_primary)
                    .child(ansi_line.plain[cursor..].to_owned()),
            );
        }
        row
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders the Mini-Herdr composer with its @-mention completion popup and Send action"
    )]
    fn render_mini_herdr_composer(
        state: &MiniHerdrWorktreeState,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let mut wrapper = div()
            .border_t_1()
            .border_color(p.border_subtle)
            .p(px(8.0))
            .flex()
            .flex_col()
            .gap(px(4.0));

        if let Some(popup) = &state.mention_popup {
            let mut list = div()
                .rounded(px(5.0))
                .border_1()
                .border_color(p.border_focus)
                .bg(p.island)
                .py(px(3.0))
                .flex()
                .flex_col();
            for (idx, candidate) in popup.candidates.iter().take(6).enumerate() {
                let selected = idx == popup.selected;
                let mut row = div()
                    .id(SharedString::from(format!("mini-herdr-mention-{idx}")))
                    .px(px(8.0))
                    .py(px(4.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .text_size(px(11.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        if let Some(wt) = this.mini_herdr.active_state_mut()
                            && let Some(pop) = &mut wt.mention_popup
                        {
                            pop.selected = idx;
                        }
                        let _ = this.mini_herdr.accept_selected_mention();
                        cx.notify();
                    }))
                    .child(candidate.label.clone())
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(p.text_muted)
                            .child(candidate.detail.clone()),
                    );
                row = if selected {
                    row.bg(p.tab_active).text_color(p.text_primary)
                } else {
                    row.text_color(p.text_secondary)
                };
                list = list.child(row);
            }
            wrapper = wrapper.child(list);
        }

        let input_display = if state.composer_input.is_empty() {
            "Prompt or command (@project, @file:, @db:source/table)".to_owned()
        } else {
            state.composer_input.clone()
        };

        wrapper.child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(4.0))
                        .bg(p.input)
                        .border_1()
                        .border_color(p.border_subtle)
                        .text_size(px(11.5))
                        .text_color(if state.composer_input.is_empty() {
                            p.text_muted
                        } else {
                            p.text_primary
                        })
                        .child(input_display),
                )
                .child(
                    div()
                        .id("mini-herdr-send-btn")
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(4.0))
                        .bg(p.tab_active)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_primary)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            if let Some(cmd) = this.mini_herdr.submit_composer() {
                                this.emit_mini_herdr_command(cmd);
                            }
                            cx.notify();
                        }))
                        .child("Send"),
                ),
        )
    }
}
