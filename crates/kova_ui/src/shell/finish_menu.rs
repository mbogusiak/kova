//! `Finish` popover and `KOVA-093` confirmation state machine for task worktrees (`KOVA-097`).
//!
//! Proposes three actions for a linked worktree:
//! 1. **Create Pull Request** (`CreatePr`)
//! 2. **Local Merge** (`LocalMerge`)
//! 3. **Cleanup Worktree** (`CleanupWorktree`)
//!
//! Safety invariants (`KOVA-093` / `KOVA-094`):
//! - `main BASE` blocks destructive cleanup and merge-into-self.
//! - Dirty worktrees or destructive cleanup require an explicit confirmation screen before
//!   emitting `WorktreeHostCommand::ExecuteFinish`.
//! - `confirm_dirty: true` is emitted **only** after explicit user confirmation.
//! - Dirty path previews are redacted via [`redact_sensitive_text`].

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Div, FontWeight, InteractiveElement as _, Keystroke, MouseButton, MouseDownEvent,
    ParentElement as _, Stateful, Styled as _, Window, div, px,
};
use kova_config::redact_sensitive_text;
use kova_core::{ProjectId, WorktreeId};

use super::worktree_bar::{WorktreeBarItem, WorktreeHostCommand};
use super::{Palette, WorkspaceShell};
use crate::dock::focus::WORKTREE_BAR_HEIGHT_PX;
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Action offered in the worktree `Finish` menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FinishActionKind {
    /// Open/prepare a pull request for the task branch.
    CreatePr,
    /// Merge the task branch locally into `main BASE`.
    LocalMerge,
    /// Remove the linked task worktree and return to `main BASE`.
    CleanupWorktree,
}

impl FinishActionKind {
    /// Display title shown in the `Finish` menu.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CreatePr => "Create Pull Request",
            Self::LocalMerge => "Local Merge into Base",
            Self::CleanupWorktree => "Cleanup Worktree",
        }
    }

    /// Short description shown under the label.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::CreatePr => "Verify branch cleanliness and create a PR",
            Self::LocalMerge => "Merge this task branch locally into main BASE",
            Self::CleanupWorktree => "Remove this linked worktree and return to main BASE",
        }
    }
}

/// Availability metadata for one [`FinishActionKind`] in the current menu target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinishActionState {
    /// The action kind.
    pub kind: FinishActionKind,
    /// Whether the action can be invoked for the current worktree.
    pub enabled: bool,
    /// Optional reason why the action is disabled.
    pub disabled_reason: Option<&'static str>,
    /// Whether the action is destructive or risky and highlighted with the destruction token.
    pub is_destructive: bool,
}

/// Explicit confirmation payload shown before executing a dirty or destructive finish action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishConfirmation {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Target worktree identity.
    pub worktree_id: WorktreeId,
    /// Branch name of the target worktree.
    pub branch: String,
    /// Selected finish action kind.
    pub kind: FinishActionKind,
    /// Number of uncommitted/untracked files in the target worktree.
    pub dirty_count: usize,
    /// Whether an agent session is currently running in this worktree.
    pub has_running_agent: bool,
    /// Redacted preview of dirty paths (`KOVA-093`).
    pub dirty_preview: Vec<String>,
    /// Whether `confirm_dirty: true` must be sent upon confirmation.
    pub requires_dirty_confirmation: bool,
}

/// Outcome of an interaction with [`FinishMenuModel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishOutcome {
    /// Close the finish popover without mutation.
    Close,
    /// Transitioned to the explicit confirmation screen (no command emitted yet).
    NeedsConfirmation(FinishConfirmation),
    /// Ready to dispatch to `kova_app`.
    Dispatch(WorktreeHostCommand),
    /// State changed internally (e.g., cancelled confirmation back to menu).
    Consumed,
    /// Action or key ignored.
    Ignored,
}

/// Headless state machine for the `Finish` popover and its `KOVA-093` confirmation flow.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinishMenuModel {
    is_open: bool,
    target: Option<WorktreeBarItem>,
    confirmation: Option<FinishConfirmation>,
}

impl FinishMenuModel {
    /// Creates a closed finish menu model.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            is_open: false,
            target: None,
            confirmation: None,
        }
    }

    /// Whether the finish menu (or its confirmation step) is currently open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.is_open
    }

    /// The worktree currently targeted by the finish menu.
    #[must_use]
    pub const fn target(&self) -> Option<&WorktreeBarItem> {
        self.target.as_ref()
    }

    /// Pending explicit confirmation state, if any.
    #[must_use]
    pub const fn confirmation(&self) -> Option<&FinishConfirmation> {
        self.confirmation.as_ref()
    }

    /// Opens the finish menu for `item`, clearing any prior confirmation.
    pub fn open_for(&mut self, item: WorktreeBarItem) {
        self.is_open = true;
        self.target = Some(item);
        self.confirmation = None;
    }

    /// Closes the finish menu and drops any pending confirmation.
    pub fn close(&mut self) {
        self.is_open = false;
        self.confirmation = None;
    }

    /// Fully resets the model (called on project switch to avoid cross-project leakage).
    pub fn reset(&mut self) {
        self.is_open = false;
        self.target = None;
        self.confirmation = None;
    }

    /// Returns the three finish actions with availability and destructive flags.
    #[must_use]
    pub fn actions(&self) -> Vec<FinishActionState> {
        let Some(target) = &self.target else {
            return Vec::new();
        };
        if target.is_main_base {
            return vec![
                FinishActionState {
                    kind: FinishActionKind::CreatePr,
                    enabled: false,
                    disabled_reason: Some("Switch to a task worktree to create a PR"),
                    is_destructive: false,
                },
                FinishActionState {
                    kind: FinishActionKind::LocalMerge,
                    enabled: false,
                    disabled_reason: Some("Cannot merge main BASE into itself"),
                    is_destructive: false,
                },
                FinishActionState {
                    kind: FinishActionKind::CleanupWorktree,
                    enabled: false,
                    disabled_reason: Some("main BASE cannot be removed"),
                    is_destructive: true,
                },
            ];
        }

        let is_dirty = target.is_dirty || target.changed_count > 0;
        let cleanup_enabled = !target.is_locked;
        vec![
            FinishActionState {
                kind: FinishActionKind::CreatePr,
                enabled: true,
                disabled_reason: None,
                is_destructive: false,
            },
            FinishActionState {
                kind: FinishActionKind::LocalMerge,
                enabled: true,
                disabled_reason: None,
                is_destructive: is_dirty || target.has_running_agent,
            },
            FinishActionState {
                kind: FinishActionKind::CleanupWorktree,
                enabled: cleanup_enabled,
                disabled_reason: if cleanup_enabled {
                    None
                } else {
                    Some("Worktree is locked")
                },
                is_destructive: true,
            },
        ]
    }

    /// Selects a finish action.
    ///
    /// - Disabled actions (e.g. `CleanupWorktree` on `main BASE`) return [`FinishOutcome::Ignored`].
    /// - `CleanupWorktree` always enters [`FinishOutcome::NeedsConfirmation`].
    /// - `LocalMerge` and `CreatePr` enter [`FinishOutcome::NeedsConfirmation`] when the worktree
    ///   is dirty or has a running agent; otherwise they dispatch immediately with
    ///   `confirm_dirty: false`.
    pub fn select_action(&mut self, kind: FinishActionKind) -> FinishOutcome {
        let Some(target) = self.target.clone() else {
            return FinishOutcome::Ignored;
        };
        let is_enabled = self
            .actions()
            .iter()
            .find(|a| a.kind == kind)
            .is_some_and(|a| a.enabled);
        if !is_enabled {
            return FinishOutcome::Ignored;
        }

        let dirty_count = if target.changed_count > 0 {
            target.changed_count
        } else {
            usize::from(target.is_dirty)
        };
        let is_dirty = target.is_dirty || dirty_count > 0;
        let needs_confirmation = match kind {
            FinishActionKind::CleanupWorktree => true,
            FinishActionKind::LocalMerge | FinishActionKind::CreatePr => {
                is_dirty || target.has_running_agent
            }
        };

        if needs_confirmation {
            let redacted_preview = target
                .dirty_preview
                .into_iter()
                .map(|line| redact_sensitive_text(&line))
                .collect();
            let confirmation = FinishConfirmation {
                project_id: target.project_id,
                worktree_id: target.worktree_id,
                branch: target.branch,
                kind,
                dirty_count,
                has_running_agent: target.has_running_agent,
                dirty_preview: redacted_preview,
                requires_dirty_confirmation: is_dirty,
            };
            self.confirmation = Some(confirmation.clone());
            return FinishOutcome::NeedsConfirmation(confirmation);
        }

        self.close();
        FinishOutcome::Dispatch(WorktreeHostCommand::ExecuteFinish {
            project_id: target.project_id,
            worktree_id: target.worktree_id,
            kind,
            confirm_dirty: false,
        })
    }

    /// Confirms the pending [`FinishConfirmation`], closing the menu and emitting
    /// [`WorktreeHostCommand::ExecuteFinish`] with `confirm_dirty` set strictly from the confirmed
    /// state.
    pub fn confirm(&mut self) -> Option<WorktreeHostCommand> {
        let conf = self.confirmation.take()?;
        self.is_open = false;
        Some(WorktreeHostCommand::ExecuteFinish {
            project_id: conf.project_id,
            worktree_id: conf.worktree_id,
            kind: conf.kind,
            confirm_dirty: conf.requires_dirty_confirmation,
        })
    }

    /// Cancels the pending confirmation without mutating the worktree.
    pub fn cancel_confirmation(&mut self) {
        self.confirmation = None;
    }

    /// Handles keyboard input while the finish menu or confirmation screen is open.
    pub fn handle_key(&mut self, key: &str) -> FinishOutcome {
        match key {
            "escape" => {
                if self.confirmation.is_some() {
                    self.confirmation = None;
                    FinishOutcome::Consumed
                } else {
                    self.close();
                    FinishOutcome::Close
                }
            }
            "enter" => self
                .confirm()
                .map_or(FinishOutcome::Ignored, FinishOutcome::Dispatch),
            _ => FinishOutcome::Ignored,
        }
    }
}

impl WorkspaceShell {
    /// Returns a read-only reference to the finish menu model.
    #[must_use]
    pub const fn finish_menu(&self) -> &FinishMenuModel {
        &self.finish_menu
    }

    /// Toggles the `Finish` popover for the active worktree.
    pub(crate) fn toggle_finish_menu(&mut self, cx: &mut Context<'_, Self>) {
        if self.finish_menu.is_open() {
            self.finish_menu.close();
            cx.notify();
            return;
        }
        let Some(active) = self.worktree_bar.active_item().cloned() else {
            return;
        };
        self.worktree_bar.close_item_menu();
        self.blocked_queue.close();
        self.new_task_modal = None;
        self.finish_menu.open_for(active);
        cx.notify();
    }

    /// Handles keyboard input while the finish menu or confirmation dialog is open.
    pub(crate) fn handle_finish_menu_key(
        &mut self,
        keystroke: &Keystroke,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.finish_menu.is_open() {
            return false;
        }
        match self.finish_menu.handle_key(keystroke.key.as_str()) {
            FinishOutcome::Close
            | FinishOutcome::Consumed
            | FinishOutcome::NeedsConfirmation(_) => {
                cx.stop_propagation();
                cx.notify();
                true
            }
            FinishOutcome::Dispatch(cmd) => {
                self.emit_worktree_command(cmd);
                cx.stop_propagation();
                cx.notify();
                true
            }
            FinishOutcome::Ignored => false,
        }
    }

    /// Renders the `Finish` popover (or explicit `KOVA-093` confirmation card) when open.
    pub(crate) fn render_finish_menu_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        if !self.finish_menu.is_open() {
            return None;
        }
        let destructive_color = hsla_from_rgba(
            cx.global::<KovaTheme>()
                .status()
                .error_breakpoint_destruction_prod,
        );
        if let Some(conf) = self.finish_menu.confirmation() {
            return Some(Self::render_finish_confirmation_card(
                conf,
                destructive_color,
                p,
                cx,
            ));
        }
        Some(self.render_finish_action_popover(destructive_color, p, cx))
    }

    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI confirmation modal builder"
    )]
    fn render_finish_confirmation_card(
        conf: &FinishConfirmation,
        destructive_color: gpui::Hsla,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<KovaTheme>();
        let blocked_color = hsla_from_rgba(theme.status().blocked_staging);
        let mut card = div()
            .id("finish-confirmation-card")
            .w(px(440.0))
            .p(px(16.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(destructive_color)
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
                    .text_color(destructive_color)
                    .child(format!("Confirm {}", conf.kind.label())),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(p.text_primary)
                    .child(format!("Target branch: {}", conf.branch)),
            );

        if conf.dirty_count > 0 {
            card = card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(blocked_color)
                    .child(format!(
                        "Uncommitted changes detected ({} files).",
                        conf.dirty_count
                    )),
            );
        }
        if conf.has_running_agent {
            card = card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(blocked_color)
                    .child("An agent session is currently active in this worktree."),
            );
        }
        if !conf.dirty_preview.is_empty() {
            let mut preview = div()
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(p.input)
                .flex()
                .flex_col()
                .gap(px(2.0));
            for line in conf.dirty_preview.iter().take(6) {
                preview = preview.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(p.text_secondary)
                        .child(line.clone()),
                );
            }
            card = card.child(preview);
        }

        card = card.child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(
                    div()
                        .id("finish-confirm-cancel-btn")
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
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                                this.finish_menu.cancel_confirmation();
                                cx.notify();
                            }),
                        )
                        .child("Cancel"),
                )
                .child(
                    div()
                        .id("finish-confirm-execute-btn")
                        .h(px(28.0))
                        .px(px(12.0))
                        .rounded(px(6.0))
                        .bg(destructive_color)
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hsla_from_rgba(theme.text().inverse))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                                if let Some(cmd) = this.finish_menu.confirm() {
                                    this.emit_worktree_command(cmd);
                                }
                                cx.notify();
                            }),
                        )
                        .child("Confirm"),
                ),
        );

        div()
            .id("finish-confirmation-scrim")
            .absolute()
            .inset_0()
            .bg(hsla_from_rgba(theme.surfaces().overlay))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _window, cx| {
                    this.finish_menu.cancel_confirmation();
                    cx.notify();
                }),
            )
            .child(card)
    }

    fn render_finish_action_popover(
        &self,
        destructive_color: gpui::Hsla,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<KovaTheme>();
        let mut popover = div()
            .id("finish-menu-popover")
            .absolute()
            .top(px(WORKTREE_BAR_HEIGHT_PX + 4.0))
            .right(px(12.0))
            .w(px(300.0))
            .p(px(8.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(hsla_from_rgba(theme.borders().strong))
            .bg(hsla_from_rgba(theme.surfaces().elevated))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            });

        for (idx, action) in self.finish_menu.actions().into_iter().enumerate() {
            let kind = action.kind;
            let title_color = if !action.enabled {
                p.text_muted
            } else if action.is_destructive {
                destructive_color
            } else {
                p.text_primary
            };
            let subtitle = action.disabled_reason.unwrap_or_else(|| kind.description());

            popover = popover.child(
                div()
                    .id(("finish-menu-action", idx))
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .when(action.enabled, |el| {
                        el.cursor_pointer()
                            .hover(move |style| style.bg(p.hover))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _window, cx| {
                                    cx.stop_propagation();
                                    if let FinishOutcome::Dispatch(cmd) =
                                        this.finish_menu.select_action(kind)
                                    {
                                        this.emit_worktree_command(cmd);
                                    }
                                    cx.notify();
                                }),
                            )
                    })
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(title_color)
                            .child(kind.label()),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(p.text_muted)
                            .child(subtitle),
                    ),
            );
        }

        popover
    }
}
