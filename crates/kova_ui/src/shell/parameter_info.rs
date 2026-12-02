//! Floating Parameter Info tooltip controller and GPUI card renderer (`KOVA-077`).

use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    ClickEvent, Context, Div, FontWeight, HighlightStyle, InteractiveElement as _, MouseButton,
    MouseDownEvent, ParentElement as _, PathBuilder, Stateful, StatefulInteractiveElement as _,
    Styled as _, StyledText, canvas, div, px,
};
use kova_core::parameter_info::{
    ParameterInfoSignature, extract_call_site, matching_close_paren_at,
    resolve_local_parameter_info,
};

use super::WorkspaceShell;
use crate::dock::project_icons::{pt, stroke_segments, vector_icon};
use crate::dock::{PaneId, TabId};
use crate::document::{ParameterInfoOutcome, ParameterInfoRequest, ParameterInfoSink};
use crate::editor::EditorView;
use crate::editor::parameter_info::{
    PARAMETER_INFO_MAX_WIDTH_PX, PARAMETER_INFO_MIN_WIDTH_PX, ParameterInfoKeyOutcome,
    ParameterInfoPlacement, ParameterInfoState, classify_parameter_info_key,
    compute_parameter_info_bounds, estimate_parameter_info_size, overload_row_highlight,
};
use crate::theme::{KovaTheme, hsla_from_rgba};

impl WorkspaceShell {
    /// Installs the host Parameter Info resolver (`KOVA-077`).
    pub fn set_parameter_info_sink(&mut self, sink: ParameterInfoSink) {
        self.parameter_info_sink = Some(sink);
    }

    /// Returns the headless Parameter Info tooltip state (`KOVA-077`).
    #[must_use]
    pub const fn parameter_info_popup(&self) -> &ParameterInfoState {
        &self.parameter_info_popup
    }

    /// Applies an immediate or asynchronous Parameter Info outcome from the host (`KOVA-077`).
    pub fn apply_parameter_info_result(
        &mut self,
        request_id: u64,
        outcome: ParameterInfoOutcome,
        cx: &mut Context<'_, Self>,
    ) {
        let matches_pending = self.pending_parameter_info_request_id == Some(request_id);
        let matches_open = self.parameter_info_popup.is_open()
            && self.parameter_info_popup.request_id() == Some(request_id);
        if !matches_pending && !matches_open {
            return;
        }

        match outcome {
            ParameterInfoOutcome::Ready {
                open_paren_byte,
                close_paren_byte,
                active_param_index,
                signatures,
                active_signature,
                is_final,
            } => {
                if matches_open {
                    self.parameter_info_popup.merge_lsp(
                        request_id,
                        signatures,
                        active_signature,
                        Some(active_param_index),
                        is_final,
                    );
                } else if !self.has_blocking_parameter_info_overlay()
                    && self.parameter_info_origin_is_active()
                    && !signatures.is_empty()
                    && self.caret_is_inside_call_parens(open_paren_byte, close_paren_byte, cx)
                {
                    self.parameter_info_bounds.set(None);
                    self.parameter_info_popup.open(
                        request_id,
                        open_paren_byte,
                        close_paren_byte,
                        signatures,
                        active_signature,
                        active_param_index,
                        is_final,
                    );
                }
                if is_final && self.pending_parameter_info_request_id == Some(request_id) {
                    self.pending_parameter_info_request_id = None;
                }
            }
            ParameterInfoOutcome::Empty { is_final } => {
                if is_final && self.pending_parameter_info_request_id == Some(request_id) {
                    self.pending_parameter_info_request_id = None;
                }
            }
        }
        cx.notify();
    }

    /// Triggers Parameter Info at the active caret (`Cmd+P` / `Ctrl+P`).
    ///
    /// When the tooltip is already open for the same call site, cycles to the next overload and
    /// refreshes `active_param_index`.
    pub(super) fn trigger_parameter_info_at_caret(&mut self, cx: &mut Context<'_, Self>) {
        if self.has_blocking_parameter_info_overlay() {
            return;
        }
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
        let (snapshot, caret_byte) = {
            let ed = editor.read(cx);
            (ed.snapshot(), ed.state().primary_head())
        };
        let Some(call_site) = extract_call_site(&snapshot, &source_path, caret_byte) else {
            self.close_parameter_info(cx);
            return;
        };

        if self.parameter_info_popup.is_open()
            && self.parameter_info_popup.open_paren_byte() == Some(call_site.open_paren_byte)
            && self.parameter_info_origin == Some((self.active_pane, active_tab_id))
        {
            self.parameter_info_popup.update_active_param(
                call_site.open_paren_byte,
                call_site.close_paren_byte,
                call_site.active_param_index,
            );
            self.parameter_info_popup.cycle_overload(1);
            cx.notify();
            return;
        }

        self.dispatch_parameter_info_request(source_path, active_tab_id, &snapshot, caret_byte, cx);
    }

    /// Opens Parameter Info immediately after accepting a completion method/constructor with
    /// parameters (`(|)`), using cached popup overloads for 0 ms responsiveness and optionally
    /// enriching via [`ParameterInfoSink`].
    pub(super) fn open_parameter_info_after_completion(
        &mut self,
        immediate_overloads: Vec<ParameterInfoSignature>,
        active_overload: usize,
        cx: &mut Context<'_, Self>,
    ) {
        if self.has_blocking_parameter_info_overlay() {
            return;
        }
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
        let (snapshot, caret_byte) = {
            let ed = editor.read(cx);
            (ed.snapshot(), ed.state().primary_head())
        };
        let Some(call_site) = extract_call_site(&snapshot, &source_path, caret_byte) else {
            return;
        };

        if immediate_overloads.is_empty() {
            self.dispatch_parameter_info_request(
                source_path,
                active_tab_id,
                &snapshot,
                caret_byte,
                cx,
            );
            return;
        }

        let request_id = self.next_parameter_info_request_id;
        self.next_parameter_info_request_id = self.next_parameter_info_request_id.wrapping_add(1);
        self.parameter_info_origin = Some((self.active_pane, active_tab_id));
        self.parameter_info_bounds.set(None);
        let has_sink = self.parameter_info_sink.is_some();
        self.parameter_info_popup.open(
            request_id,
            call_site.open_paren_byte,
            call_site.close_paren_byte,
            immediate_overloads,
            Some(active_overload),
            call_site.active_param_index,
            !has_sink,
        );
        if has_sink {
            self.pending_parameter_info_request_id = Some(request_id);
            self.send_to_parameter_info_sink(request_id, source_path, &snapshot, caret_byte);
        } else {
            self.pending_parameter_info_request_id = None;
        }
        cx.notify();
    }

    fn dispatch_parameter_info_request(
        &mut self,
        source_path: PathBuf,
        active_tab_id: TabId,
        snapshot: &kova_buffer::BufferSnapshot,
        caret_byte: usize,
        cx: &mut Context<'_, Self>,
    ) {
        let request_id = self.next_parameter_info_request_id;
        self.next_parameter_info_request_id = self.next_parameter_info_request_id.wrapping_add(1);
        self.pending_parameter_info_request_id = Some(request_id);
        self.parameter_info_origin = Some((self.active_pane, active_tab_id));

        if self.parameter_info_sink.is_some() {
            self.send_to_parameter_info_sink(request_id, source_path, snapshot, caret_byte);
            return;
        }

        // Standalone shell fallback without a host sink: run Level-1 locally.
        let open_buffers: Vec<(PathBuf, String)> = self
            .documents
            .iter()
            .map(|(path, buf)| (path.clone(), buf.snapshot().text()))
            .collect();
        let workspace_files: Vec<PathBuf> = self
            .project_tree
            .file_paths()
            .map(std::path::Path::to_path_buf)
            .collect();
        let source_text = snapshot.text();
        let outcome = extract_call_site(snapshot, &source_path, caret_byte).map_or(
            ParameterInfoOutcome::Empty { is_final: true },
            |ctx| {
                let signatures = resolve_local_parameter_info(
                    &ctx,
                    &source_text,
                    &open_buffers,
                    self.project.root(),
                    &workspace_files,
                );
                if signatures.is_empty() {
                    ParameterInfoOutcome::Empty { is_final: true }
                } else {
                    ParameterInfoOutcome::Ready {
                        open_paren_byte: ctx.open_paren_byte,
                        close_paren_byte: ctx.close_paren_byte,
                        active_param_index: ctx.active_param_index,
                        signatures,
                        active_signature: Some(0),
                        is_final: true,
                    }
                }
            },
        );
        self.apply_parameter_info_result(request_id, outcome, cx);
    }

    fn send_to_parameter_info_sink(
        &self,
        request_id: u64,
        source_path: PathBuf,
        snapshot: &kova_buffer::BufferSnapshot,
        caret_byte: usize,
    ) {
        let Some(sink) = self.parameter_info_sink.clone() else {
            return;
        };
        let open_buffers: Vec<(PathBuf, String)> = self
            .documents
            .iter()
            .map(|(path, buf)| (path.clone(), buf.snapshot().text()))
            .collect();
        let workspace_files: Vec<PathBuf> = self
            .project_tree
            .file_paths()
            .map(std::path::Path::to_path_buf)
            .collect();
        sink(ParameterInfoRequest {
            request_id,
            project_root: self.project.root_owned(),
            source_path,
            source_text: snapshot.text(),
            cursor_byte: caret_byte,
            open_buffers,
            workspace_files,
        });
    }

    /// Updates `active_param_index` or dismisses the tooltip after an edit or caret movement.
    pub(super) fn sync_parameter_info_with_caret(
        &mut self,
        editor: &gpui::Entity<EditorView>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.parameter_info_popup.is_open() {
            return;
        }
        if self.active_editor().is_none_or(|active| active != editor) {
            self.close_parameter_info(cx);
            return;
        }
        let Some(open_paren_byte) = self.parameter_info_popup.open_paren_byte() else {
            self.close_parameter_info(cx);
            return;
        };
        let Some(source_path) = self.active_document_key() else {
            self.close_parameter_info(cx);
            return;
        };
        let (snapshot, caret_byte, cursor_count) = {
            let ed = editor.read(cx);
            (ed.snapshot(), ed.state().primary_head(), ed.cursor_count())
        };
        if cursor_count != 1 || caret_byte <= open_paren_byte {
            self.close_parameter_info(cx);
            return;
        }
        let is_open_paren = snapshot
            .slice_bytes(open_paren_byte..open_paren_byte + 1)
            .is_ok_and(|s| s == "(");
        if !is_open_paren {
            self.close_parameter_info(cx);
            return;
        }

        if let Some(cs) = extract_call_site(&snapshot, &source_path, caret_byte) {
            if cs.open_paren_byte == open_paren_byte {
                if self.parameter_info_popup.update_active_param(
                    cs.open_paren_byte,
                    cs.close_paren_byte,
                    cs.active_param_index,
                ) {
                    cx.notify();
                }
                return;
            }
            if cs.open_paren_byte > open_paren_byte {
                // Inside a nested call: stay open as long as caret remains inside `open_paren_byte`.
                let close = matching_close_paren_at(&snapshot, open_paren_byte);
                if close.is_some_and(|c| caret_byte > c) {
                    self.close_parameter_info(cx);
                }
                return;
            }
            // Moved out into an enclosing outer call.
            self.close_parameter_info(cx);
            return;
        }

        let close = matching_close_paren_at(&snapshot, open_paren_byte);
        if close.is_some_and(|c| caret_byte > c) {
            self.close_parameter_info(cx);
        }
    }

    /// Closes the Parameter Info tooltip and cancels any pending request.
    pub(super) fn close_parameter_info(&mut self, cx: &mut Context<'_, Self>) {
        self.pending_parameter_info_request_id = None;
        self.parameter_info_origin = None;
        self.parameter_info_bounds.set(None);
        if self.parameter_info_popup.close() {
            cx.notify();
        }
    }

    fn parameter_info_origin_is_active(&self) -> bool {
        let Some((pane_id, tab_id)) = self.parameter_info_origin else {
            return true;
        };
        self.active_pane == pane_id
            && self
                .panes
                .get(&pane_id)
                .and_then(|p| p.tabs.active_tab_id())
                == Some(tab_id)
    }

    fn caret_is_inside_call_parens(
        &self,
        open_paren_byte: usize,
        close_paren_byte: Option<usize>,
        cx: &Context<'_, Self>,
    ) -> bool {
        let Some(editor) = self.active_editor() else {
            return true;
        };
        let caret = editor.read(cx).state().primary_head();
        caret > open_paren_byte && close_paren_byte.is_none_or(|c| caret <= c)
    }

    pub(super) fn has_blocking_parameter_info_overlay(&self) -> bool {
        self.settings_open
            || self.commit_panel_open
            || self.branches_popup_open
            || self.open_project_modal.is_some()
            || self.new_item_modal.is_open()
            || self.find_in_files.is_open()
            || self.search_everywhere.is_open()
            || self.ex_line.is_some()
            || self.debugger.evaluate_modal().is_some()
            || self.completion_popup.is_open()
            || self.context_menu.is_some()
            || self.project_dropdown.is_some()
            || self.project_options_open
            || self.add_source_modal.is_some()
    }

    pub(super) fn handle_parameter_info_key_capture(
        &mut self,
        keystroke: &gpui::Keystroke,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.parameter_info_popup.is_open() {
            return false;
        }
        match classify_parameter_info_key(keystroke) {
            ParameterInfoKeyOutcome::Close => {
                self.close_parameter_info(cx);
                cx.stop_propagation();
                true
            }
            ParameterInfoKeyOutcome::PassThrough => false,
        }
    }

    pub(super) fn handle_parameter_info_outside_click(
        &mut self,
        event: &MouseDownEvent,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.parameter_info_popup.is_open() {
            return;
        }
        let inside_card = self
            .parameter_info_bounds
            .get()
            .is_some_and(|bounds| bounds.contains(&event.position));
        if inside_card {
            return;
        }
        // Let clicks inside the active editor surface update the caret first;
        // `sync_parameter_info_with_caret` keeps the tooltip open if the click landed inside `(...)`
        // and closes it immediately if the click moved outside `(...)`.
        let inside_active_editor = self
            .active_editor()
            .is_some_and(|ed| ed.read(cx).contains_window_point(event.position));
        if !inside_active_editor {
            self.close_parameter_info(cx);
        }
    }

    /// Renders the floating GPUI Parameter Info tooltip (`KOVA-077` §FR-3).
    pub(super) fn render_parameter_info_overlay(
        &self,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        if !self.parameter_info_popup.is_open() {
            return None;
        }
        let signatures = self.parameter_info_popup.signatures();
        if signatures.is_empty() {
            return None;
        }
        let anchor_byte = self.parameter_info_popup.anchor_byte()?;
        let editor = self.active_editor()?.read(cx);
        let caret = editor
            .caret_window_rect_at(anchor_byte)
            .or_else(|| editor.primary_caret_window_rect())?;

        let (est_w, est_h) = estimate_parameter_info_size(signatures);
        let bounds = compute_parameter_info_bounds(caret, est_w, est_h, self.viewport_px);

        let theme = cx.global::<KovaTheme>();
        let elevated = hsla_from_rgba(theme.surfaces().elevated);
        let border_strong = hsla_from_rgba(theme.borders().strong);
        let text_primary = hsla_from_rgba(theme.text().primary);
        let text_secondary = hsla_from_rgba(theme.text().secondary);
        let text_muted = hsla_from_rgba(theme.text().muted);
        let active_param_index = self.parameter_info_popup.active_param_index();

        let bounds_slot = Rc::clone(&self.parameter_info_bounds);
        let mut card = div()
            .id("parameter-info-tooltip")
            .absolute()
            .left(px(bounds.x))
            .top(px(bounds.y))
            .min_w(px(PARAMETER_INFO_MIN_WIDTH_PX.min(bounds.width)))
            .max_w(px(PARAMETER_INFO_MAX_WIDTH_PX.min(bounds.width)))
            .w(px(bounds.width))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(border_strong)
            .bg(elevated)
            .shadow_lg()
            .occlude()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down(MouseButton::Right, |_: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
            })
            .child(
                canvas(
                    move |painted_bounds, _, _| {
                        bounds_slot.set(Some(painted_bounds));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            );

        for (idx, sig) in signatures.iter().enumerate() {
            card = card.child(Self::render_parameter_info_row(
                idx,
                sig,
                active_param_index,
                (text_primary, text_secondary, text_muted),
                cx,
            ));
        }

        let pointer = render_pointer_triangle(bounds.placement, elevated, border_strong);
        let arrow_left = (bounds.arrow_offset_x - 6.0).max(6.0);
        let pointer_wrap = match bounds.placement {
            ParameterInfoPlacement::Above => div()
                .absolute()
                .left(px(arrow_left))
                .bottom(px(-6.0))
                .child(pointer),
            ParameterInfoPlacement::Below => div()
                .absolute()
                .left(px(arrow_left))
                .top(px(-6.0))
                .child(pointer),
        };

        Some(card.child(pointer_wrap))
    }

    /// Renders one overload row with the active parameter in bold (`KOVA-077` §FR-3).
    fn render_parameter_info_row(
        idx: usize,
        sig: &ParameterInfoSignature,
        active_param_index: usize,
        (text_primary, text_secondary, text_muted): (gpui::Hsla, gpui::Hsla, gpui::Hsla),
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let row_hl = overload_row_highlight(sig, active_param_index);
        let base_color = if row_hl.is_incompatible {
            text_muted
        } else {
            text_secondary
        };
        let highlights: Vec<(Range<usize>, HighlightStyle)> = row_hl
            .active_param_range
            .into_iter()
            .map(|range| {
                (
                    range,
                    HighlightStyle {
                        color: Some(text_primary),
                        font_weight: Some(FontWeight::BOLD),
                        ..HighlightStyle::default()
                    },
                )
            })
            .collect();

        let mut row = div()
            .id(("parameter-info-row", idx))
            .w_full()
            .font_family("JetBrains Mono")
            .text_size(px(12.5))
            .line_height(px(18.0))
            .text_color(base_color)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                if let ParameterInfoState::Open {
                    active_overload,
                    signatures,
                    ..
                } = &mut this.parameter_info_popup
                    && idx < signatures.len()
                {
                    *active_overload = idx;
                    cx.notify();
                }
            }))
            .child(StyledText::new(sig.display.clone()).with_highlights(highlights));

        if sig.is_deprecated {
            row = row.line_through();
        }
        row
    }
}

fn render_pointer_triangle(
    placement: ParameterInfoPlacement,
    fill_color: gpui::Hsla,
    border_color: gpui::Hsla,
) -> gpui::AnyElement {
    vector_icon(12.0, 6.0, move |ox, oy, window| {
        let (p1, tip, p2) = match placement {
            ParameterInfoPlacement::Above => ((0.5, 0.0), (6.0, 5.5), (11.5, 0.0)),
            ParameterInfoPlacement::Below => ((0.5, 6.0), (6.0, 0.5), (11.5, 6.0)),
        };
        let mut fill = PathBuilder::fill();
        fill.move_to(pt(ox, oy, p1.0, p1.1));
        fill.line_to(pt(ox, oy, tip.0, tip.1));
        fill.line_to(pt(ox, oy, p2.0, p2.1));
        fill.close();
        if let Ok(path) = fill.build() {
            window.paint_path(path, fill_color);
        }
        stroke_segments(window, 1.0, border_color, &[&[p1, tip, p2]], ox, oy);
    })
}

/// Extracts matching overload signatures from the open completion popup before closing it,
/// returning `Some((overloads, active_overload))` when the accepted item is a callable with
/// parameters (and not a `::` method reference).
pub(super) fn extract_completion_parameter_overloads(
    popup: &crate::editor::completion::CompletionPopupState,
    index: usize,
) -> Option<(Vec<ParameterInfoSignature>, usize)> {
    let item = popup.filtered().get(index)?;
    let selected = &item.proposal;
    let is_ref = popup.is_method_reference() || selected.is_method_reference;
    if !selected.is_callable || is_ref || !selected.has_params {
        return None;
    }

    let mut overloads = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut active_overload = 0usize;

    for cand in popup.all_proposals() {
        if cand.label != selected.label || !cand.is_callable || cand.is_method_reference {
            continue;
        }
        let Some(raw_params) = cand.params_signature.as_deref() else {
            continue;
        };
        let sig = kova_core::parameter_info::parse_signature_params_with_flags(
            raw_params,
            cand.is_deprecated,
        );
        if seen.insert(sig.display.clone()) {
            if cand.params_signature == selected.params_signature {
                active_overload = overloads.len();
            }
            overloads.push(sig);
        }
    }

    Some((overloads, active_overload))
}

#[allow(dead_code, reason = "origin tuple aliases active pane and tab")]
type _ParameterInfoOrigin = (PaneId, TabId);
