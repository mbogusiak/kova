//! *Refactor This...* popup and direct refactoring shortcuts for [`WorkspaceShell`]
//! (`KOVA-084`).
//!
//! Every refactoring is planned by the local engine in `kova_core::refactor`, so the popup and
//! the shortcuts work immediately, without waiting for `jdt.ls`.

use gpui::{
    ClickEvent, Context, Div, InteractiveElement as _, MouseButton, MouseDownEvent,
    ParentElement as _, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Window, div, px,
};
use kova_core::refactor::{RefactorKind, RefactorMenuItem};

use super::WorkspaceShell;
use crate::controls::ControlPalette;
use crate::document::StatusKind;
use crate::editor::completion::PopupBounds;
use crate::editor::quick_fix::compute_quick_fix_popup_bounds;
use crate::editor::refactor::{
    REFACTOR_HEADER_HEIGHT_PX, REFACTOR_POPUP_WIDTH_PX, REFACTOR_ROW_HEIGHT_PX, RefactorChoice,
    RefactorKeyOutcome, classify_refactor_key,
};
use crate::theme::{KovaTheme, hsla_from_rgba};

impl WorkspaceShell {
    /// Opens the *Refactor This...* popup at the caret of the active editor.
    pub(super) fn trigger_refactor_this(&mut self, cx: &mut Context<'_, Self>) {
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_quick_fix_popup(cx);
        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        let Some(active_tab_id) = self
            .panes
            .get(&self.active_pane)
            .and_then(|pane| pane.tabs.active_tab_id())
        else {
            return;
        };
        let (items, anchor, read_only) = {
            let ed = editor.read(cx);
            (
                ed.refactor_menu(kova_core::Platform::current()),
                ed.state().primary_head(),
                ed.state().is_read_only(),
            )
        };
        if read_only {
            self.set_notice(StatusKind::Info, "The file is read-only".to_owned(), cx);
            return;
        }
        self.refactor_popup.open_with(anchor, items);
        self.refactor_origin = Some((self.active_pane, active_tab_id));
        cx.notify();
    }

    /// Closes the *Refactor This...* popup.
    pub(crate) fn close_refactor_popup(&mut self, cx: &mut Context<'_, Self>) {
        if self.refactor_popup.is_open() || self.refactor_origin.is_some() {
            self.refactor_popup.close();
            self.refactor_origin = None;
            cx.notify();
        }
    }

    /// Runs `kind` on the active editor (popup row or direct shortcut).
    pub(super) fn run_refactor(
        &mut self,
        kind: RefactorKind,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        // Close every popup first: the edit below emits `EditorEvent::Edited`.
        self.close_refactor_popup(cx);
        self.close_quick_fix_popup(cx);
        self.close_completion_popup(cx);
        if kind == RefactorKind::Rename {
            self.rename_reference_at_caret(window, cx);
            return;
        }
        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        let outcome = editor.update(cx, |ed, cx| ed.run_refactor(kind, window, cx));
        window.focus(editor.read(cx).focus_handle());
        match outcome {
            Ok(summary) => {
                let multi = editor.read(cx).state().cursor_count() > 1;
                let message = if multi {
                    format!("{summary} (type to rename, Esc to finish)")
                } else {
                    summary
                };
                self.set_notice(StatusKind::Info, message, cx);
            }
            Err(reason) => {
                self.set_notice(
                    StatusKind::Warning,
                    format!("{}: {reason}", kind.title().trim_end_matches("...")),
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn accept_refactor_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match self.refactor_popup.choice_at(index) {
            RefactorChoice::Run(kind) => self.run_refactor(kind, window, cx),
            RefactorChoice::Disabled(reason) => {
                self.set_notice(StatusKind::Info, reason, cx);
            }
            RefactorChoice::None => {}
        }
    }

    /// Routes a key to the open popup. Returns `true` when the key was consumed.
    pub(super) fn handle_refactor_key_capture(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.refactor_popup.is_open() {
            return false;
        }
        match classify_refactor_key(keystroke) {
            RefactorKeyOutcome::Close => self.close_refactor_popup(cx),
            RefactorKeyOutcome::Move(delta) => {
                self.refactor_popup.move_selection(delta);
                cx.notify();
            }
            RefactorKeyOutcome::Accept => {
                let index = self.refactor_popup.selected();
                self.accept_refactor_row(index, window, cx);
            }
            RefactorKeyOutcome::Choose(index) => self.accept_refactor_row(index, window, cx),
            RefactorKeyOutcome::PassThrough => {
                self.close_refactor_popup(cx);
                return false;
            }
        }
        cx.stop_propagation();
        true
    }

    /// Closes the popup on a click outside of it.
    pub(super) fn handle_refactor_outside_click(
        &mut self,
        event: &MouseDownEvent,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.refactor_popup.is_open() {
            return;
        }
        let inside = self.current_refactor_popup_bounds(cx).is_some_and(|b| {
            b.contains_point(f32::from(event.position.x), f32::from(event.position.y))
        });
        if !inside {
            self.close_refactor_popup(cx);
        }
    }

    fn current_refactor_popup_bounds(&self, cx: &Context<'_, Self>) -> Option<PopupBounds> {
        if !self.refactor_popup.is_open() {
            return None;
        }
        let editor = self.active_editor()?.read(cx);
        let caret = editor
            .caret_window_rect_at(self.refactor_popup.anchor_byte())
            .or_else(|| editor.primary_caret_window_rect())?;
        Some(compute_quick_fix_popup_bounds(
            caret,
            REFACTOR_POPUP_WIDTH_PX,
            self.refactor_popup.estimated_height(),
            self.viewport_px,
        ))
    }

    pub(super) fn render_refactor_overlay(&self, cx: &Context<'_, Self>) -> Option<Div> {
        let bounds = self.current_refactor_popup_bounds(cx)?;
        let theme = cx.global::<KovaTheme>().clone();
        let p = ControlPalette::from_theme(&theme);
        let elevated = hsla_from_rgba(theme.surfaces().elevated);
        let border_strong = hsla_from_rgba(theme.borders().strong);
        let border_subtle = hsla_from_rgba(theme.borders().subtle);
        let text_muted = hsla_from_rgba(theme.text().muted);

        let header = div()
            .h(px(REFACTOR_HEADER_HEIGHT_PX))
            .w_full()
            .px(px(10.0))
            .flex()
            .items_center()
            .border_b_1()
            .border_color(border_subtle)
            .text_size(px(12.0))
            .text_color(text_muted)
            .child("Refactor This");

        let selected = self.refactor_popup.selected();
        let mut rows = div().w_full().py(px(4.0)).flex().flex_col();
        for (idx, item) in self.refactor_popup.items().iter().enumerate() {
            rows = rows.child(render_refactor_row(
                idx,
                item,
                idx == selected,
                &theme,
                &p,
                cx,
            ));
        }

        let card = div()
            .id("refactor-this-popup")
            .absolute()
            .left(px(bounds.x))
            .top(px(bounds.y))
            .w(px(bounds.width))
            .rounded(px(8.0))
            .border_1()
            .border_color(border_strong)
            .bg(elevated)
            .overflow_hidden()
            .shadow_lg()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
            })
            .child(header)
            .child(rows);
        Some(div().absolute().inset_0().child(card))
    }
}

fn render_refactor_row(
    index: usize,
    item: &RefactorMenuItem,
    selected: bool,
    theme: &KovaTheme,
    p: &ControlPalette,
    cx: &Context<'_, WorkspaceShell>,
) -> Stateful<Div> {
    let active_bg = hsla_from_rgba(theme.surfaces().active);
    let muted = hsla_from_rgba(theme.text().muted);
    let enabled = item.is_enabled();
    let label_color = if enabled { p.text } else { muted };
    let mut row = div()
        .id(("refactor-row", index))
        .h(px(REFACTOR_ROW_HEIGHT_PX))
        .w_full()
        .px(px(10.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            cx.stop_propagation();
            this.accept_refactor_row(index, window, cx);
        }));
    if selected {
        row = row.bg(active_bg);
    }
    let number = if index < 9 {
        format!("{}.", index + 1)
    } else {
        String::new()
    };
    row.child(
        div()
            .w(px(16.0))
            .flex_none()
            .text_size(px(12.0))
            .text_color(muted)
            .child(SharedString::from(number)),
    )
    .child(
        div()
            .flex_1()
            .min_w(px(0.0))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_size(px(13.0))
            .text_color(label_color)
            .child(SharedString::from(item.title)),
    )
    .child(
        div()
            .flex_none()
            .text_size(px(11.5))
            .text_color(muted)
            .child(SharedString::from(item.shortcut)),
    )
}
