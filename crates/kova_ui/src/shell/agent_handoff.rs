//! GPUI preview/confirmation modal and `WorkspaceShell` integration for Crash/Debug-to-Agent
//! handoff (`KOVA-106`).

use std::collections::BTreeMap;

use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement as _, MouseButton, MouseDownEvent,
    ParentElement as _, Stateful, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use kova_theme::RgbaColor;

use super::{Palette, ProjectRunStatus, WorkspaceShell};
use crate::agent_handoff::{
    AgentHandoffCommand, AgentHandoffKeyOutcome, AgentHandoffModalModel, AgentHandoffResult,
    AgentHandoffSink, DebugStateInput, HandoffMode, HandoffPayload, RunFailureInput,
};
use crate::dock::{DockToolId, FocusedRegion};
use crate::document::StatusKind;
use crate::mini_herdr::MiniHerdrTabKind;
use crate::theme::hsla_from_rgba;

/// Pure headless eligibility predicate for contextual `⌘⇧F` (`Ctrl+Shift+F` on Linux)
/// Crash/Debug-to-Agent handoff routing (`KOVA-106`, `KOVA-115`).
///
/// Returns `true` **only** when keyboard focus is in the bottom panel on `Run`, `Tests`, or
/// `Debug` **and** that surface currently has an eligible failure or active/suspended debug
/// state. In every other state (including idle Run/Tests/Debug tabs), `⌘⇧F` routes to
/// *Find in Files*.
#[must_use]
pub const fn is_run_debug_handoff_eligible(
    focused: FocusedRegion,
    bottom_open: Option<DockToolId>,
    run_exit_code: Option<i32>,
    has_test_failures: bool,
    has_active_or_suspended_debug: bool,
) -> bool {
    if !matches!(focused, FocusedRegion::BottomPanel) {
        return false;
    }
    match bottom_open {
        Some(DockToolId::Debug) => has_active_or_suspended_debug,
        Some(DockToolId::Tests) => has_test_failures,
        Some(DockToolId::Run) => matches!(run_exit_code, Some(code) if code != 0),
        _ => false,
    }
}

impl WorkspaceShell {
    /// Installs the host callback delivering confirmed [`AgentHandoffCommand`]s (`KOVA-106`).
    pub fn set_agent_handoff_sink(&mut self, sink: AgentHandoffSink) {
        self.agent_handoff_sink = Some(sink);
    }

    /// Returns a read-only reference to the headless [`AgentHandoffModalModel`].
    #[must_use]
    pub const fn agent_handoff_modal(&self) -> &AgentHandoffModalModel {
        &self.agent_handoff_modal
    }

    /// Returns `true` when keyboard focus is inside a Run/Tests/Debug context **and** there is an
    /// eligible failure or active/suspended debug state where `⌘⇧F` (`Ctrl+Shift+F` on Linux)
    /// dispatches Crash/Debug-to-Agent handoff instead of Find in Files (`KOVA-106`, `KOVA-115`).
    #[must_use]
    pub fn is_run_debug_handoff_context(&self) -> bool {
        let run_exit_code = match &self.project_run_status {
            Some(ProjectRunStatus::Finished { exit_code }) => *exit_code,
            _ => None,
        };
        let has_test_failures = self
            .test_runner
            .run()
            .is_some_and(|run| !run.failed_targets().is_empty());
        let has_active_or_suspended_debug =
            self.debugger.status().is_active() || !self.debugger.frames().is_empty();
        is_run_debug_handoff_eligible(
            self.dock_layout.focused,
            self.dock_layout.bottom_open,
            run_exit_code,
            has_test_failures,
            has_active_or_suspended_debug,
        )
    }

    /// Dispatches `⌘⇧F` (`ShellAction::HandoffToAgent`) based on the active Run/Tests/Debug tab.
    pub(super) fn trigger_run_debug_handoff(&mut self, cx: &mut Context<'_, Self>) {
        match self.dock_layout.bottom_open {
            Some(DockToolId::Debug) => self.open_debug_state_handoff_preview(cx),
            Some(DockToolId::Run | DockToolId::Tests) => self.open_run_failure_handoff_preview(cx),
            _ => {
                self.set_notice(
                    StatusKind::Info,
                    "Focus the Run, Tests, or Debug panel to send context to the active worktree agent"
                        .to_owned(),
                    cx,
                );
            }
        }
    }

    /// Assembles a redacted [`HandoffMode::RunFailure`] payload from the active Run/Tests view
    /// and opens the preview/confirmation modal without mutating Run/Debug state.
    pub(super) fn open_run_failure_handoff_preview(&mut self, cx: &mut Context<'_, Self>) {
        let Some(active_key) = self.active_worktree.clone() else {
            self.set_notice(
                StatusKind::Warning,
                "No active worktree context: open a project worktree with an active agent before sending"
                    .to_owned(),
                cx,
            );
            return;
        };

        let worktree_root = self.project.root_owned().unwrap_or_default();
        let project_root = worktree_root.clone();

        let is_tests_tab = self.dock_layout.bottom_open == Some(DockToolId::Tests);
        let (command_or_profile, args, exit_code, log_lines, env) = if is_tests_tab {
            let label = self
                .test_runner
                .request()
                .map_or_else(|| "Tests".to_owned(), |req| req.label.clone());
            let args = self
                .test_runner
                .request()
                .map(|req| req.targets.clone())
                .unwrap_or_default();
            let env = self
                .test_runner
                .request()
                .map(|req| req.env.clone())
                .unwrap_or_default();
            let lines: Vec<String> = self
                .test_runner
                .output()
                .iter()
                .map(|line| line.text.clone())
                .collect();
            let code = self
                .test_runner
                .run()
                .and_then(|run| (!run.failed_targets().is_empty()).then_some(1));
            (label, args, code, lines, env)
        } else {
            let label = self
                .project_run_label
                .borrow()
                .as_ref()
                .map_or_else(|| "Run".to_owned(), |(_, lbl)| lbl.clone());
            let code = match &self.project_run_status {
                Some(ProjectRunStatus::Finished { exit_code }) => *exit_code,
                _ => None,
            };
            let lines: Vec<String> = self
                .bottom_panel
                .build_logs()
                .iter()
                .map(|line| line.text.clone())
                .collect();
            (label, Vec::new(), code, lines, BTreeMap::new())
        };

        let port = self
            .active_port_badge
            .as_ref()
            .and_then(|badge| badge.active_port.or(badge.configured_port));

        let input = RunFailureInput {
            project_id: active_key.project_id,
            worktree_id: active_key.worktree_id,
            project_root,
            worktree_root,
            command_or_profile,
            args,
            exit_code,
            signal: None,
            log_lines,
            port,
            env,
        };

        let payload = HandoffPayload::assemble_run_failure(&input);
        let target_label = self.active_worktree_agent_label();
        self.agent_handoff_modal.open_preview(payload, target_label);
        cx.notify();
    }

    /// Assembles a redacted [`HandoffMode::DebugState`] payload from the active Debugger state
    /// and opens the preview/confirmation modal without mutating Debug state.
    pub(super) fn open_debug_state_handoff_preview(&mut self, cx: &mut Context<'_, Self>) {
        let Some(active_key) = self.active_worktree.clone() else {
            self.set_notice(
                StatusKind::Warning,
                "No active worktree context: open a project worktree with an active agent before sending"
                    .to_owned(),
                cx,
            );
            return;
        };

        let Some(request) = self
            .debugger
            .build_handoff_request(Some(active_key.worktree_id.clone()))
        else {
            self.set_notice(
                StatusKind::Info,
                "Start or suspend a debug session before sending debug state".to_owned(),
                cx,
            );
            return;
        };

        let worktree_root = self.project.root_owned().unwrap_or_default();
        let project_root = worktree_root.clone();

        let input = DebugStateInput::from_debugger_model(
            active_key.project_id,
            active_key.worktree_id,
            project_root,
            worktree_root,
            &self.debugger,
            &request,
        );
        let payload = HandoffPayload::assemble_debug_state(&input);
        let target_label = self.active_worktree_agent_label();
        self.agent_handoff_modal.open_preview(payload, target_label);
        cx.notify();
    }

    /// Applies the host delivery outcome (`KOVA-106`) while keeping Run/Debug panels intact.
    pub fn apply_agent_handoff_result(
        &mut self,
        result: AgentHandoffResult,
        cx: &mut Context<'_, Self>,
    ) {
        self.agent_handoff_modal.apply_result(&result);
        if result.succeeded {
            self.set_notice(StatusKind::Info, result.message, cx);
            if let Some(session_id) = result.target_session_id {
                self.focus_mini_herdr_session(&session_id, cx);
            }
        } else {
            self.set_notice(StatusKind::Warning, result.message, cx);
        }
        cx.notify();
    }

    fn active_worktree_agent_label(&self) -> Option<String> {
        let wt = self.mini_herdr.active_state()?;
        wt.sessions_for_tab(MiniHerdrTabKind::Agent)
            .into_iter()
            .next()
            .map(|session| session.title.clone())
    }

    fn emit_confirmed_handoff(&mut self, command: AgentHandoffCommand, cx: &mut Context<'_, Self>) {
        if let Some(sink) = &self.agent_handoff_sink {
            sink(command);
        } else {
            let result = AgentHandoffResult {
                project_id: command.payload.project_id,
                worktree_id: command.payload.worktree_id,
                mode: command.payload.mode,
                succeeded: false,
                target_session_id: None,
                message:
                    "Agent handoff host is unavailable: start Kova with Herdr connected to deliver payloads."
                        .to_owned(),
            };
            self.apply_agent_handoff_result(result, cx);
        }
    }

    /// Routes keystrokes while the Crash/Debug-to-Agent preview modal is open.
    pub(super) fn handle_agent_handoff_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.agent_handoff_modal.is_open() {
            return false;
        }
        match self.agent_handoff_modal.handle_key(&keystroke.key) {
            AgentHandoffKeyOutcome::Cancel | AgentHandoffKeyOutcome::Consumed => {
                cx.notify();
                true
            }
            AgentHandoffKeyOutcome::Confirm(command) => {
                self.emit_confirmed_handoff(*command, cx);
                cx.notify();
                true
            }
            AgentHandoffKeyOutcome::Ignored => false,
        }
    }

    /// Renders the Crash/Debug-to-Agent preview/confirmation modal overlay when open.
    pub(super) fn render_agent_handoff_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        let payload = self.agent_handoff_modal.payload()?;
        let target_label = self
            .agent_handoff_modal
            .target_agent_label()
            .unwrap_or("No live agent detected in active worktree");
        let redaction_badge = if payload.redaction_count > 0 {
            format!("{} secret(s) redacted", payload.redaction_count)
        } else {
            "Redaction verified".to_owned()
        };
        let accent = match payload.mode {
            HandoffMode::RunFailure => hsla_from_rgba(RgbaColor::rgba(0xE0, 0x6C, 0x75, 0xFF)),
            HandoffMode::DebugState => hsla_from_rgba(RgbaColor::rgba(0x61, 0xAF, 0xEF, 0xFF)),
        };
        let dark_ink = hsla_from_rgba(RgbaColor::rgba(0x0B, 0x0E, 0x14, 0xFF));
        let backdrop = hsla_from_rgba(RgbaColor::rgba(0x00, 0x00, 0x00, 0x99));

        let mut card = div()
            .id("kova-agent-handoff-card")
            .w(px(640.0))
            .max_w(px(720.0))
            .bg(p.island)
            .border_1()
            .border_color(p.border_subtle)
            .rounded(px(8.0))
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
            })
            .child(render_handoff_header(
                payload.mode,
                accent,
                dark_ink,
                redaction_badge,
                p,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(format!("Worktree: {}", payload.worktree_id))
                    .child(format!("Target agent: {target_label}")),
            );

        if let Some(err) = self.agent_handoff_modal.error_message() {
            card = card.child(render_handoff_error_banner(err.to_owned(), p));
        }

        card = card
            .child(render_handoff_preview_box(&payload.formatted_prompt, p))
            .child(self.render_handoff_footer(accent, dark_ink, p, cx));

        Some(
            div()
                .id("kova-agent-handoff-backdrop")
                .absolute()
                .inset_0()
                .bg(backdrop)
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                })
                .child(card),
        )
    }

    fn render_handoff_footer(
        &self,
        accent: gpui::Hsla,
        dark_ink: gpui::Hsla,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let sending = self.agent_handoff_modal.is_sending();
        let cancel_click = cx.listener(|this, _: &ClickEvent, _window: &mut Window, cx| {
            this.agent_handoff_modal.cancel();
            cx.notify();
        });
        let confirm_click = cx.listener(|this, _: &ClickEvent, _window: &mut Window, cx| {
            if let Some(command) = this.agent_handoff_modal.confirm() {
                this.emit_confirmed_handoff(command, cx);
                cx.notify();
            }
        });
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .child(
                div()
                    .id("kova-agent-handoff-cancel")
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(p.border_subtle)
                    .text_xs()
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .on_click(cancel_click)
                    .child("Cancel (Esc)"),
            )
            .child(
                div()
                    .id("kova-agent-handoff-confirm")
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded(px(5.0))
                    .bg(accent)
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(dark_ink)
                    .cursor_pointer()
                    .on_click(confirm_click)
                    .child(if sending {
                        "Sending..."
                    } else {
                        "Confirm & Send (Enter)"
                    }),
            )
    }
}

fn render_handoff_header(
    mode: HandoffMode,
    accent: gpui::Hsla,
    dark_ink: gpui::Hsla,
    redaction_badge: String,
    p: Palette,
) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(accent)
                        .text_color(dark_ink)
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(mode.badge_label()),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_primary)
                        .child(mode.title()),
                ),
        )
        .child(
            div()
                .text_xs()
                .text_color(p.text_muted)
                .child(redaction_badge),
        )
}

fn render_handoff_error_banner(err: String, p: Palette) -> Div {
    let err_border = hsla_from_rgba(RgbaColor::rgba(0xE0, 0x6C, 0x75, 0xFF));
    let err_bg = hsla_from_rgba(RgbaColor::rgba(0xE0, 0x6C, 0x75, 0x22));
    div()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(err_border)
        .bg(err_bg)
        .text_xs()
        .text_color(p.text_primary)
        .child(err)
}

fn render_handoff_preview_box(formatted_prompt: &str, p: Palette) -> Stateful<Div> {
    let mut preview_box = div()
        .id("kova-agent-handoff-preview")
        .max_h(px(320.0))
        .p(px(10.0))
        .rounded(px(6.0))
        .bg(p.input)
        .border_1()
        .border_color(p.border_subtle)
        .flex()
        .flex_col()
        .gap(px(2.0))
        .text_xs()
        .text_color(p.text_secondary);
    for line in formatted_prompt.lines().take(28) {
        preview_box = preview_box.child(div().child(line.to_owned()));
    }
    preview_box
}
