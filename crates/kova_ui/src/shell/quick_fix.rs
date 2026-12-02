//! Floating Quick Fix (`Alt+Enter` / `Option+Enter`) popup controller, `F1` side preview card,
//! and gutter lightbulb / diagnostic squiggle sync for [`WorkspaceShell`] (`KOVA-081`).

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, ClickEvent, Context, Div, Hsla, InteractiveElement as _, IntoElement as _,
    MouseButton, MouseDownEvent, ParentElement as _, PathBuilder, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px, rgb,
};
use kova_core::quick_fix::{QuickFixItem, QuickFixKind, QuickFixPreview, QuickFixResolver};

use super::WorkspaceShell;
use crate::controls::ControlPalette;
use crate::dock::ProblemEntry;
use crate::dock::project_icons::{pt, vector_icon};
use crate::document::{
    QuickFixExecuteOutcome, QuickFixExecuteRequest, QuickFixExecuteSink, QuickFixOutcome,
    QuickFixRequest, QuickFixSink, StatusKind,
};
use crate::editor::EditorDiagnostic;
use crate::editor::completion::PopupBounds;
use crate::editor::quick_fix::{
    QUICK_FIX_FOOTER_HEIGHT_PX, QUICK_FIX_MAX_VISIBLE_ROWS, QUICK_FIX_POPUP_WIDTH_PX,
    QUICK_FIX_PREVIEW_WIDTH_PX, QUICK_FIX_ROW_HEIGHT_PX, QuickFixKeyOutcome, QuickFixPopupState,
    classify_quick_fix_key, compute_quick_fix_popup_bounds, compute_quick_fix_preview_bounds,
    estimate_quick_fix_popup_height,
};
use crate::theme::{KovaTheme, hsla_from_rgba};

impl WorkspaceShell {
    /// Installs the host Quick Fix resolver (`KOVA-081`).
    pub fn set_quick_fix_sink(&mut self, sink: QuickFixSink) {
        self.quick_fix_sink = Some(sink);
    }

    /// Installs the host lazy-LSP Quick Fix executor (`KOVA-081`).
    pub fn set_quick_fix_execute_sink(&mut self, sink: QuickFixExecuteSink) {
        self.quick_fix_execute_sink = Some(sink);
    }

    /// Returns the headless Quick Fix popup state (`KOVA-081`).
    #[must_use]
    pub const fn quick_fix_popup(&self) -> &QuickFixPopupState {
        &self.quick_fix_popup
    }

    /// Applies an immediate Level-1 or asynchronous Level-2 Quick Fix outcome (`KOVA-081`).
    pub fn apply_quick_fix_result(
        &mut self,
        request_id: u64,
        outcome: QuickFixOutcome,
        cx: &mut Context<'_, Self>,
    ) {
        let matches_pending = self.pending_quick_fix_request_id == Some(request_id);
        let matches_open =
            self.quick_fix_popup.is_open() && self.quick_fix_popup.request_id() == request_id;
        if !matches_pending && !matches_open {
            return;
        }

        match outcome {
            QuickFixOutcome::Ready {
                anchor_byte,
                items,
                is_final,
            } => {
                if self.quick_fix_popup.is_open() && self.quick_fix_popup.request_id() == request_id
                {
                    self.quick_fix_popup.merge_lsp_items(request_id, items);
                } else if !items.is_empty() {
                    self.quick_fix_popup
                        .open_with(request_id, anchor_byte, items);
                }
                if is_final {
                    self.pending_quick_fix_request_id = None;
                }
            }
            QuickFixOutcome::Empty { is_final } => {
                if is_final {
                    self.pending_quick_fix_request_id = None;
                }
            }
        }
        cx.notify();
    }

    /// Applies edits returned by an asynchronous lazy LSP `apply_code_action` execution (`KOVA-081`).
    pub fn apply_quick_fix_executed(
        &mut self,
        outcome: QuickFixExecuteOutcome,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(msg) = outcome.message {
            self.set_notice(StatusKind::Info, msg, cx);
        }
        if outcome.edits.is_empty() {
            cx.notify();
            return;
        }
        let target_key = outcome.source_path;
        let matching_editor = self
            .active_editor()
            .filter(|_| {
                self.active_document_key()
                    .is_some_and(|active| active == target_key)
            })
            .cloned();
        if let Some(editor) = matching_editor {
            editor.update(cx, |ed, cx| {
                ed.apply_quick_fix_edits(&outcome.edits, window, cx);
            });
            window.focus(editor.read(cx).focus_handle());
        }
        cx.notify();
    }

    /// Opens the Quick Fix popup (`Alt+Enter` / `Option+Enter` or gutter red lightbulb click).
    pub(super) fn trigger_quick_fix(
        &mut self,
        override_byte: Option<usize>,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        let Some(source_path) = self.active_document_key() else {
            return;
        };
        let Some(active_tab_id) = self
            .panes
            .get(&self.active_pane)
            .and_then(|pane| pane.tabs.active_tab_id())
        else {
            return;
        };
        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        let (snapshot, cursor_byte, read_only) = {
            let ed = editor.read(cx);
            let byte = override_byte.unwrap_or_else(|| ed.state().primary_head());
            (ed.snapshot(), byte, ed.state().is_read_only())
        };
        if read_only {
            return;
        }

        let request_id = self.next_quick_fix_request_id;
        self.next_quick_fix_request_id = self.next_quick_fix_request_id.wrapping_add(1);
        self.pending_quick_fix_request_id = Some(request_id);
        self.quick_fix_origin = Some((self.active_pane, active_tab_id));

        let open_buffers: Vec<(PathBuf, String)> = self
            .documents
            .iter()
            .map(|(path, buf)| (path.clone(), buf.snapshot().text()))
            .collect();
        let workspace_files: Vec<PathBuf> = self
            .project_tree
            .file_paths()
            .map(Path::to_path_buf)
            .collect();
        let source_text = snapshot.text();

        if let Some(sink) = self.quick_fix_sink.clone() {
            sink(QuickFixRequest {
                request_id,
                project_root: self.project.root_owned(),
                source_path,
                source_text,
                cursor_byte,
                open_buffers,
                workspace_files,
            });
            return;
        }

        // Standalone shell fallback without host sink: run Level-1 locally.
        let items = QuickFixResolver::resolve(
            &snapshot,
            &source_path,
            cursor_byte,
            &[],
            &open_buffers,
            &workspace_files,
        );
        let outcome = if items.is_empty() {
            QuickFixOutcome::Empty { is_final: true }
        } else {
            QuickFixOutcome::Ready {
                anchor_byte: cursor_byte,
                items,
                is_final: true,
            }
        };
        self.apply_quick_fix_result(request_id, outcome, cx);
    }

    pub(crate) fn close_quick_fix_popup(&mut self, cx: &mut Context<'_, Self>) {
        if self.quick_fix_popup.is_open()
            || self.pending_quick_fix_request_id.is_some()
            || self.quick_fix_origin.is_some()
        {
            self.quick_fix_popup.close();
            self.pending_quick_fix_request_id = None;
            self.quick_fix_origin = None;
            cx.notify();
        }
    }

    pub(super) fn handle_quick_fix_key_capture(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.quick_fix_popup.is_open() {
            return false;
        }
        match classify_quick_fix_key(keystroke) {
            QuickFixKeyOutcome::Close => {
                self.close_quick_fix_popup(cx);
                cx.stop_propagation();
                true
            }
            QuickFixKeyOutcome::Move(delta) => {
                self.quick_fix_popup.move_selection(delta);
                cx.stop_propagation();
                cx.notify();
                true
            }
            QuickFixKeyOutcome::TogglePreview => {
                self.quick_fix_popup.toggle_preview();
                cx.stop_propagation();
                cx.notify();
                true
            }
            QuickFixKeyOutcome::Accept => {
                let selected = self.quick_fix_popup.selected();
                self.execute_quick_fix_at(selected, window, cx);
                cx.stop_propagation();
                cx.notify();
                true
            }
            QuickFixKeyOutcome::PassThrough => {
                // Close popup when user invokes another action or moves horizontally.
                let key = keystroke.key.as_str();
                if matches!(key, "left" | "right" | "home" | "end") {
                    self.close_quick_fix_popup(cx);
                }
                false
            }
        }
    }

    pub(super) fn execute_quick_fix_at(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(item) = self.quick_fix_popup.item_at(index).cloned() else {
            self.close_quick_fix_popup(cx);
            return;
        };
        let request_id = self.quick_fix_popup.request_id();
        self.close_quick_fix_popup(cx);

        match item.kind {
            QuickFixKind::RenameReference => {
                self.rename_reference_at_caret(window, cx);
                return;
            }
            QuickFixKind::AgentContext => {
                let file_label = self
                    .active_document_key()
                    .map_or_else(|| "current file".to_owned(), |p| p.display().to_string());
                self.set_notice(
                    StatusKind::Info,
                    format!("Added context from {file_label} to agent"),
                    cx,
                );
                return;
            }
            QuickFixKind::LspCodeAction if item.edits.is_empty() => {
                if let (Some(lsp_idx), Some(sink), Some(source_path)) = (
                    item.lsp_action_index,
                    self.quick_fix_execute_sink.clone(),
                    self.active_document_key(),
                ) {
                    sink(QuickFixExecuteRequest {
                        request_id,
                        lsp_action_index: lsp_idx,
                        source_path,
                        project_root: self.project.root_owned(),
                    });
                }
                return;
            }
            _ => {}
        }

        if let Some(editor) = self.active_editor().cloned()
            && !item.edits.is_empty()
        {
            editor.update(cx, |ed, cx| {
                ed.apply_quick_fix_edits(&item.edits, window, cx);
            });
            window.focus(editor.read(cx).focus_handle());
        }
        cx.notify();
    }

    pub(super) fn rename_reference_at_caret(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        let cursor_count = editor.update(cx, |ed, cx| {
            ed.select_all_occurrences(window, cx);
            ed.cursor_count()
        });
        window.focus(editor.read(cx).focus_handle());
        if cursor_count > 0 {
            self.set_notice(
                StatusKind::Info,
                "Editing all occurrences of symbol (Esc to finish)".to_owned(),
                cx,
            );
        }
    }

    pub(super) fn handle_quick_fix_outside_click(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.quick_fix_popup.is_open() {
            return;
        }
        let px_x = f32::from(event.position.x);
        let px_y = f32::from(event.position.y);
        let in_main = self
            .current_quick_fix_popup_bounds(cx)
            .is_some_and(|b| b.contains_point(px_x, px_y));
        let in_preview = self
            .current_quick_fix_preview_bounds(cx)
            .is_some_and(|b| b.contains_point(px_x, px_y));
        if !in_main && !in_preview {
            self.close_quick_fix_popup(cx);
        }
    }

    fn current_quick_fix_popup_bounds(&self, cx: &Context<'_, Self>) -> Option<PopupBounds> {
        if !self.quick_fix_popup.is_open() {
            return None;
        }
        let editor = self.active_editor()?.read(cx);
        let caret = editor
            .caret_window_rect_at(self.quick_fix_popup.anchor_byte())
            .or_else(|| editor.primary_caret_window_rect())?;
        let height = estimate_quick_fix_popup_height(self.quick_fix_popup.items());
        Some(compute_quick_fix_popup_bounds(
            caret,
            QUICK_FIX_POPUP_WIDTH_PX,
            height,
            self.viewport_px,
        ))
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "preview line count fits cleanly in f32"
    )]
    fn current_quick_fix_preview_bounds(&self, cx: &Context<'_, Self>) -> Option<PopupBounds> {
        if !self.quick_fix_popup.is_open() || !self.quick_fix_popup.preview_visible() {
            return None;
        }
        let preview = self.quick_fix_popup.selected_preview()?;
        let main = self.current_quick_fix_popup_bounds(cx)?;
        let lines = preview.preview_lines.len().clamp(1, 8);
        let height = (lines as f32) * 20.0 + 16.0;
        Some(compute_quick_fix_preview_bounds(
            main,
            QUICK_FIX_PREVIEW_WIDTH_PX,
            height,
            self.viewport_px,
        ))
    }

    /// Replaces inline squiggles and gutter quick-fix indicators for all open editors showing
    /// `file` (`KOVA-081`).
    pub fn set_editor_diagnostics(
        &self,
        file: &Path,
        diagnostics: &[EditorDiagnostic],
        cx: &mut Context<'_, Self>,
    ) {
        let Some(document) = self.documents.get(file) else {
            return;
        };
        for state in self.panes.values() {
            for editor in state.editors.values() {
                if editor.read(cx).shared_buffer().same_document(document) {
                    let diags = diagnostics.to_vec();
                    editor.update(cx, |ed, cx| ed.set_diagnostics(diags, cx));
                }
            }
        }
    }

    pub(super) fn sync_editor_diagnostics_from_problems(
        &self,
        document: &crate::editor::SharedBuffer,
        problems: &[ProblemEntry],
        cx: &mut Context<'_, Self>,
    ) {
        let snap = document.snapshot();
        let mut diagnostics = Vec::with_capacity(problems.len());
        for prob in problems {
            let row = prob.line.saturating_sub(1);
            if row >= snap.len_lines() {
                continue;
            }
            let line_start = snap.rope().line_to_byte(row);
            let line_len = snap.line_len_bytes(row).unwrap_or(0);
            let col_offset = prob.col.saturating_sub(1).min(line_len);
            let byte_start = snap.clamp_byte_to_char_boundary(line_start + col_offset);
            let byte_end =
                snap.clamp_byte_to_char_boundary((byte_start + 1).min(line_start + line_len));
            diagnostics.push(EditorDiagnostic {
                row,
                byte_range: byte_start..byte_end.max(byte_start),
                severity: prob.severity,
                message: prob.message.clone(),
                has_quick_fix: true,
            });
        }
        for state in self.panes.values() {
            for editor in state.editors.values() {
                if editor.read(cx).shared_buffer().same_document(document) {
                    let diags = diagnostics.clone();
                    editor.update(cx, |ed, cx| ed.set_diagnostics(diags, cx));
                }
            }
        }
    }

    pub(super) fn render_quick_fix_overlay(&self, cx: &Context<'_, Self>) -> Option<Div> {
        let bounds = self.current_quick_fix_popup_bounds(cx)?;
        let theme = cx.global::<KovaTheme>().clone();
        let elevated = hsla_from_rgba(theme.surfaces().elevated);
        let border_strong = hsla_from_rgba(theme.borders().strong);
        let border_subtle = hsla_from_rgba(theme.borders().subtle);
        let text_muted = hsla_from_rgba(theme.text().muted);
        let p = ControlPalette::from_theme(&theme);

        let items = self.quick_fix_popup.items();
        let selected = self.quick_fix_popup.selected();
        let mut rows_col = div().w_full().py(px(4.0)).flex().flex_col();
        let mut saw_primary = false;
        let mut inserted_sep = false;

        for (idx, item) in items.iter().take(QUICK_FIX_MAX_VISIBLE_ROWS).enumerate() {
            if !item.is_secondary {
                saw_primary = true;
            } else if saw_primary && !inserted_sep {
                inserted_sep = true;
                rows_col = rows_col.child(div().my(px(4.0)).h(px(1.0)).w_full().bg(border_subtle));
            }
            rows_col = rows_col.child(render_quick_fix_row(
                idx,
                item,
                idx == selected,
                &theme,
                &p,
                cx,
            ));
        }

        let footer = div()
            .h(px(QUICK_FIX_FOOTER_HEIGHT_PX))
            .w_full()
            .px(px(10.0))
            .border_t_1()
            .border_color(border_subtle)
            .flex()
            .items_center()
            .text_size(px(11.5))
            .text_color(text_muted)
            .child("Press F1 to toggle preview");

        let main_card = div()
            .id("quick-fix-popup")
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
            .child(rows_col)
            .child(footer);

        let preview_card = self
            .current_quick_fix_preview_bounds(cx)
            .zip(self.quick_fix_popup.selected_preview())
            .map(|(pb, preview)| render_quick_fix_preview_card(pb, preview, &theme));

        Some(
            div()
                .absolute()
                .inset_0()
                .child(main_card)
                .children(preview_card),
        )
    }
}

fn render_quick_fix_row(
    index: usize,
    item: &QuickFixItem,
    selected: bool,
    theme: &KovaTheme,
    p: &ControlPalette,
    cx: &Context<'_, WorkspaceShell>,
) -> Stateful<Div> {
    let active_bg = hsla_from_rgba(theme.surfaces().active);
    let lightbulb_color = hsla_from_rgba(theme.editor().diagnostic_error);

    let icon_slot = if item.shows_lightbulb {
        render_popup_red_lightbulb(lightbulb_color)
    } else {
        div().w(px(16.0)).h(px(16.0)).flex_none().into_any_element()
    };

    let mut row = div()
        .id(("quick-fix-row", index))
        .h(px(QUICK_FIX_ROW_HEIGHT_PX))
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
            this.execute_quick_fix_at(index, window, cx);
        }));

    if selected {
        row = row.bg(active_bg);
    }

    row.child(icon_slot).child(
        div()
            .flex_1()
            .min_w(px(0.0))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_size(px(13.0))
            .text_color(p.text)
            .child(SharedString::from(item.title.clone())),
    )
}

fn render_quick_fix_preview_card(
    bounds: PopupBounds,
    preview: &QuickFixPreview,
    theme: &KovaTheme,
) -> Stateful<Div> {
    let editor_bg = hsla_from_rgba(theme.editor().background);
    let border_strong = hsla_from_rgba(theme.borders().strong);
    let gutter_fg = hsla_from_rgba(theme.gutter().line_number);
    let code_fg = hsla_from_rgba(theme.editor().foreground);

    let mut lines_col = div()
        .w_full()
        .px(px(10.0))
        .py(px(8.0))
        .flex()
        .flex_col()
        .gap(px(2.0));
    for (offset, text) in preview.preview_lines.iter().take(8).enumerate() {
        let line_no = preview.target_line + offset;
        lines_col = lines_col.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(10.0))
                .font_family("JetBrains Mono")
                .text_size(px(12.5))
                .child(
                    div()
                        .flex_none()
                        .text_color(gutter_fg)
                        .child(SharedString::from(line_no.to_string())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(code_fg)
                        .child(SharedString::from(text.clone())),
                ),
        );
    }

    div()
        .id("quick-fix-preview-card")
        .absolute()
        .left(px(bounds.x))
        .top(px(bounds.y))
        .w(px(bounds.width))
        .rounded(px(8.0))
        .border_1()
        .border_color(border_strong)
        .bg(editor_bg)
        .overflow_hidden()
        .shadow_lg()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .child(lines_col)
}

fn render_popup_red_lightbulb(color: Hsla) -> AnyElement {
    let notch: Hsla = rgb(0x001E_1F22).into();
    vector_icon(16.0, 16.0, move |ox, oy, window| {
        let mut bulb = PathBuilder::fill();
        bulb.move_to(pt(ox, oy, 8.0, 2.2));
        bulb.line_to(pt(ox, oy, 11.4, 3.4));
        bulb.line_to(pt(ox, oy, 12.5, 6.8));
        bulb.line_to(pt(ox, oy, 10.8, 9.8));
        bulb.line_to(pt(ox, oy, 10.2, 11.2));
        bulb.line_to(pt(ox, oy, 5.8, 11.2));
        bulb.line_to(pt(ox, oy, 5.2, 9.8));
        bulb.line_to(pt(ox, oy, 3.5, 6.8));
        bulb.line_to(pt(ox, oy, 4.6, 3.4));
        bulb.close();
        if let Ok(path) = bulb.build() {
            window.paint_path(path, color);
        }
        // Base cap
        crate::dock::project_icons::paint_rounded_rect(
            window,
            (ox, oy),
            (6.2, 11.8, 3.6, 1.5),
            0.5,
            color,
        );
        // Exclamation mark inside the bulb
        crate::dock::project_icons::paint_rounded_rect(
            window,
            (ox, oy),
            (7.35, 4.5, 1.3, 3.1),
            0.3,
            notch,
        );
        crate::dock::project_icons::paint_rounded_rect(
            window,
            (ox, oy),
            (7.35, 8.4, 1.3, 1.3),
            0.3,
            notch,
        );
    })
}
