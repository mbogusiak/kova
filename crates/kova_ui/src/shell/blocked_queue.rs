//! Global cross-project `Blocked` agent queue (`⌘J` / `Ctrl+J`, `KOVA-097`).
//!
//! Aggregates blocked Herdr sessions across all open/registered projects. Activating an entry
//! emits [`WorktreeHostCommand::ActivateBlockedTarget`] to focus the exact `(ProjectId, WorktreeId,
//! session_id)` — it **never** sends automatic `Y/N` or `force` input (KOVA-102 contract).

use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement as _, Keystroke, MouseButton,
    MouseDownEvent, ParentElement as _, Stateful, StatefulInteractiveElement as _, Styled as _,
    Window, div, px,
};
use kova_config::redact_sensitive_text;
use kova_core::{ProjectId, WorktreeId};

use super::worktree_bar::WorktreeHostCommand;
use super::{Palette, WorkspaceShell};
use crate::theme::{KovaTheme, hsla_from_rgba};

/// One blocked agent entry in the global cross-project queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedQueueItem {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Human-readable project display name.
    pub project_name: String,
    /// Owning worktree identity.
    pub worktree_id: WorktreeId,
    /// Checked-out branch name in that worktree.
    pub worktree_branch: String,
    /// Stable Herdr session identifier.
    pub session_id: String,
    /// Agent/provider label (e.g. `"claude"`, `"codex"`, `"gemini"`).
    pub agent_name: String,
    /// Short category badge (e.g. `"PERMISSION"`, `"QUESTION"`, `"AUTH"`).
    pub reason_badge: String,
    /// Redacted human-readable prompt summary (`KOVA-093`).
    pub summary: String,
    /// Optional relative or formatted timestamp when the session became blocked.
    pub since: Option<String>,
}

/// Global cross-project snapshot of currently blocked agents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockedQueueSnapshot {
    /// Blocked agent entries across all projects.
    pub items: Vec<BlockedQueueItem>,
}

/// Outcome of feeding a key to [`BlockedQueueModel::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockedQueueKeyOutcome {
    /// `Esc`: close the queue overlay.
    Close,
    /// `Enter`: activate the selected cross-project `(project_id, worktree_id, session_id)`.
    Activate(WorktreeHostCommand),
    /// Navigation or filter edit handled.
    Consumed,
    /// Key ignored.
    Ignored,
}

/// Headless model for the global cross-project `Blocked` agent queue (`⌘J`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockedQueueModel {
    is_open: bool,
    items: Vec<BlockedQueueItem>,
    selected: usize,
    filter: String,
}

impl BlockedQueueModel {
    /// Creates an empty, closed blocked queue model.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            is_open: false,
            items: Vec::new(),
            selected: 0,
            filter: String::new(),
        }
    }

    /// Whether the queue overlay is currently open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.is_open
    }

    /// Appends or replaces an attention alert item (used by `kova notify` / IPC, `KOVA-143`).
    pub fn push_item(&mut self, item: BlockedQueueItem) {
        if let Some(existing) = self
            .items
            .iter_mut()
            .find(|existing| existing.session_id == item.session_id)
        {
            *existing = item;
        } else {
            self.items.push(item);
        }
    }

    /// Total number of blocked agents across all projects.
    #[must_use]
    pub fn count(&self) -> usize {
        self.items.len()
    }

    /// Whether the top-bar `Blocked` badge should use the `status.blocked_staging` (`#E5A00D`)
    /// alert fill (strictly `true` only when `count() > 0`).
    #[must_use]
    pub fn badge_is_alert(&self) -> bool {
        !self.items.is_empty()
    }

    /// Returns all blocked items (unfiltered).
    #[must_use]
    pub fn items(&self) -> &[BlockedQueueItem] {
        &self.items
    }

    /// Returns the current filter query.
    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Returns the currently highlighted index within [`Self::filtered_items`].
    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    /// Opens the queue overlay and resets the filter/selection.
    pub fn open(&mut self) {
        self.is_open = true;
        self.filter.clear();
        self.selected = 0;
    }

    /// Closes the queue overlay.
    pub fn close(&mut self) {
        self.is_open = false;
        self.filter.clear();
    }

    /// Toggles the queue overlay open or closed.
    pub fn toggle(&mut self) {
        if self.is_open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Replaces the global queue snapshot, redacting all summaries under `KOVA-093`.
    pub fn apply_snapshot(&mut self, snapshot: BlockedQueueSnapshot) {
        self.items = snapshot
            .items
            .into_iter()
            .map(|mut item| {
                item.summary = redact_sensitive_text(&item.summary);
                item.reason_badge = redact_sensitive_text(&item.reason_badge);
                item
            })
            .collect();
        self.clamp_selection();
    }

    /// Returns items matching the active case-insensitive filter (project, branch, agent, reason,
    /// or summary).
    #[must_use]
    pub fn filtered_items(&self) -> Vec<&BlockedQueueItem> {
        let query = self.filter.trim().to_ascii_lowercase();
        if query.is_empty() {
            return self.items.iter().collect();
        }
        self.items
            .iter()
            .filter(|item| {
                item.project_name.to_ascii_lowercase().contains(&query)
                    || item.worktree_branch.to_ascii_lowercase().contains(&query)
                    || item.agent_name.to_ascii_lowercase().contains(&query)
                    || item.reason_badge.to_ascii_lowercase().contains(&query)
                    || item.summary.to_ascii_lowercase().contains(&query)
            })
            .collect()
    }

    /// Activates the filtered item at `filtered_index`, closing the overlay and returning
    /// [`WorktreeHostCommand::ActivateBlockedTarget`].
    pub fn activate_index(&mut self, filtered_index: usize) -> Option<WorktreeHostCommand> {
        let target = self.filtered_items().get(filtered_index).copied()?.clone();
        self.close();
        Some(WorktreeHostCommand::ActivateBlockedTarget {
            project_id: target.project_id,
            worktree_id: target.worktree_id,
            session_id: target.session_id,
        })
    }

    /// Handles a keyboard event while the queue overlay is open.
    pub fn handle_key(&mut self, key: &str, key_char: Option<&str>) -> BlockedQueueKeyOutcome {
        match key {
            "escape" => {
                self.close();
                BlockedQueueKeyOutcome::Close
            }
            "up" => {
                let len = self.filtered_items().len();
                if len > 0 {
                    self.selected = if self.selected == 0 {
                        len - 1
                    } else {
                        self.selected - 1
                    };
                }
                BlockedQueueKeyOutcome::Consumed
            }
            "down" => {
                let len = self.filtered_items().len();
                if len > 0 {
                    self.selected = (self.selected + 1) % len;
                }
                BlockedQueueKeyOutcome::Consumed
            }
            "enter" => self
                .activate_index(self.selected)
                .map_or(BlockedQueueKeyOutcome::Consumed, |cmd| {
                    BlockedQueueKeyOutcome::Activate(cmd)
                }),
            "backspace" => {
                self.filter.pop();
                self.clamp_selection();
                BlockedQueueKeyOutcome::Consumed
            }
            _ => {
                if let Some(ch) = key_char
                    && !ch.is_empty()
                    && !ch.chars().any(char::is_control)
                {
                    self.filter.push_str(ch);
                    self.clamp_selection();
                    BlockedQueueKeyOutcome::Consumed
                } else {
                    BlockedQueueKeyOutcome::Ignored
                }
            }
        }
    }

    fn clamp_selection(&mut self) {
        let len = self.filtered_items().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

impl WorkspaceShell {
    /// Returns a read-only reference to the global blocked queue model.
    #[must_use]
    pub const fn blocked_queue(&self) -> &BlockedQueueModel {
        &self.blocked_queue
    }

    /// Applies a global cross-project [`BlockedQueueSnapshot`] from `kova_app`.
    pub fn apply_blocked_queue_snapshot(
        &mut self,
        snapshot: BlockedQueueSnapshot,
        cx: &mut Context<'_, Self>,
    ) {
        self.blocked_queue.apply_snapshot(snapshot);
        cx.notify();
    }

    /// Toggles the global `Blocked` queue overlay (`⌘J`).
    pub(crate) fn toggle_blocked_queue(&mut self, cx: &mut Context<'_, Self>) {
        self.worktree_bar.close_item_menu();
        self.finish_menu.close();
        self.new_task_modal = None;
        self.blocked_queue.toggle();
        cx.notify();
    }

    /// Handles keyboard input while the blocked queue overlay is open.
    pub(crate) fn handle_blocked_queue_key(
        &mut self,
        keystroke: &Keystroke,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.blocked_queue.is_open() {
            return false;
        }
        if keystroke.modifiers.platform || keystroke.modifiers.control || keystroke.modifiers.alt {
            if keystroke.key.as_str() == "escape" {
                self.blocked_queue.close();
                cx.notify();
            }
            cx.stop_propagation();
            return true;
        }
        match self
            .blocked_queue
            .handle_key(keystroke.key.as_str(), keystroke.key_char.as_deref())
        {
            BlockedQueueKeyOutcome::Close | BlockedQueueKeyOutcome::Consumed => {
                cx.stop_propagation();
                cx.notify();
                true
            }
            BlockedQueueKeyOutcome::Activate(cmd) => {
                self.emit_worktree_command(cmd);
                cx.stop_propagation();
                cx.notify();
                true
            }
            BlockedQueueKeyOutcome::Ignored => {
                cx.stop_propagation();
                true
            }
        }
    }

    /// Renders the global `Blocked` agent queue overlay (`⌘J`) when open.
    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI overlay layout builder"
    )]
    pub(crate) fn render_blocked_queue_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        if !self.blocked_queue.is_open() {
            return None;
        }
        let theme = cx.global::<KovaTheme>();
        let filtered = self.blocked_queue.filtered_items();
        let selected = self.blocked_queue.selected();
        let blocked_accent = hsla_from_rgba(theme.status().blocked_staging);

        let mut list = div()
            .id("blocked-queue-list")
            .max_h(px(360.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(4.0));

        if filtered.is_empty() {
            list = list.child(
                div()
                    .py(px(24.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(p.text_muted)
                    .child("No blocked agents"),
            );
        } else {
            for (idx, item) in filtered.into_iter().enumerate() {
                list = list.child(Self::render_blocked_queue_row(
                    idx,
                    item,
                    idx == selected,
                    blocked_accent,
                    p,
                    cx,
                ));
            }
        }

        let card = div()
            .id("blocked-queue-card")
            .w(px(560.0))
            .p(px(14.0))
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
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child(format!("Blocked Agents ({})", self.blocked_queue.count())),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.text_muted)
                            .child("↑/↓ Select • Enter Focus • Esc Close"),
                    ),
            )
            .child(
                div()
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(p.border_subtle)
                    .bg(p.input)
                    .flex()
                    .items_center()
                    .text_size(px(12.0))
                    .text_color(if self.blocked_queue.filter().is_empty() {
                        p.text_muted
                    } else {
                        p.text_primary
                    })
                    .child(if self.blocked_queue.filter().is_empty() {
                        "Filter by project, branch, agent…".to_owned()
                    } else {
                        self.blocked_queue.filter().to_owned()
                    }),
            )
            .child(list);

        Some(
            div()
                .id("blocked-queue-scrim")
                .absolute()
                .inset_0()
                .bg(hsla_from_rgba(theme.surfaces().overlay))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _window, cx| {
                        this.blocked_queue.close();
                        cx.notify();
                    }),
                )
                .child(card),
        )
    }

    fn render_blocked_queue_row(
        idx: usize,
        item: &BlockedQueueItem,
        is_selected: bool,
        blocked_accent: gpui::Hsla,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let inverse_text = hsla_from_rgba(cx.global::<KovaTheme>().text().inverse);
        div()
            .id(("blocked-queue-row", idx))
            .p(px(10.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(if is_selected {
                blocked_accent
            } else {
                p.border_subtle
            })
            .bg(if is_selected { p.active } else { p.island })
            .hover(move |style| style.bg(p.hover))
            .cursor_pointer()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                if let Some(cmd) = this.blocked_queue.activate_index(idx) {
                    this.emit_worktree_command(cmd);
                }
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_primary)
                                    .child(format!(
                                        "{} / {}",
                                        item.project_name, item.worktree_branch
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.text_secondary)
                                    .child(item.agent_name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(blocked_accent)
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(inverse_text)
                            .child(item.reason_badge.clone()),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text_secondary)
                    .child(item.summary.clone()),
            )
    }
}
