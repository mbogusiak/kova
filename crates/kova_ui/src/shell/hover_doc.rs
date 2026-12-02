//! Floating Quick Documentation overlay controller and GPUI card renderer (`KOVA-075`).

use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, Div, FontStyle, FontWeight, HighlightStyle,
    Hsla, InteractiveElement as _, MouseButton, MouseDownEvent, ParentElement as _, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, StyledText, UnderlineStyle, Window,
    canvas, div, px,
};
use kova_core::diagnostics::{DiagnosticSeverity, EditorDiagnostic};
use kova_core::hover::{
    HoverDocOrigin, HoverDocTrigger, HoverJavadoc, HoverJumpTarget, HoverQuickDoc,
    HoverSignatureTokenKind, resolve_local_hover_doc,
};
use kova_core::navigation::extract_symbol_query;

use super::WorkspaceShell;
use crate::controls::ControlPalette;
use crate::dock::project_icons::{
    ProjectIconPalette, paint_folder_outline, paint_rounded_rect, render_folder_icon,
    stroke_segments, vector_icon,
};
use crate::dock::{PaneId, TabId};
use crate::document::{HoverDocOutcome, HoverDocRequest, HoverDocSink, StatusKind};
use crate::editor::hover_doc::{
    HOVER_DOC_DISMISS_DELAY_MS, HOVER_DOC_MAX_HEIGHT_PX, HOVER_DOC_MAX_WIDTH_PX,
    HOVER_DOC_MIN_WIDTH_PX, HoverKeyOutcome, HoverPopupState, classify_hover_doc_key,
    compute_hover_popup_bounds, estimate_hover_card_size,
};
use crate::theme::{KovaTheme, hsla_from_rgba};

impl WorkspaceShell {
    /// Installs the host Quick Documentation resolver (`KOVA-075`).
    pub fn set_hover_doc_sink(&mut self, sink: HoverDocSink) {
        self.hover_doc_sink = Some(sink);
    }

    /// Returns the headless Quick Documentation popup state (`KOVA-075`).
    #[must_use]
    pub const fn hover_doc_popup(&self) -> &HoverPopupState {
        &self.hover_doc_popup
    }

    /// Applies an immediate or asynchronous Quick Documentation outcome (`KOVA-075`).
    pub fn apply_hover_doc_result(
        &mut self,
        request_id: u64,
        outcome: HoverDocOutcome,
        cx: &mut Context<'_, Self>,
    ) {
        let matches_pending = self.pending_hover_doc_request_id == Some(request_id);
        let matches_open =
            self.hover_doc_popup.is_open() && self.hover_doc_popup.request_id() == Some(request_id);
        if !matches_pending && !matches_open {
            return;
        }

        match outcome {
            HoverDocOutcome::Ready {
                doc,
                ident_range,
                is_final,
            } => {
                if matches_open {
                    self.hover_doc_popup.merge_lsp(request_id, doc, is_final);
                } else if !self.has_blocking_hover_overlay() && self.hover_doc_origin_is_active() {
                    let trigger = self
                        .pending_hover_doc_trigger
                        .unwrap_or(HoverDocTrigger::MouseHover);
                    let anchor_byte = self
                        .pending_hover_doc_anchor_byte
                        .unwrap_or(ident_range.start);
                    self.hover_doc_bounds.set(None);
                    self.hover_doc_card_hovered = false;
                    self.hover_doc_dismiss_epoch = self.hover_doc_dismiss_epoch.wrapping_add(1);
                    let diagnostics = self.active_diagnostics_in_range(&ident_range, cx);
                    self.hover_doc_popup.open_with_diagnostics(
                        request_id,
                        trigger,
                        ident_range,
                        anchor_byte,
                        Some(doc),
                        diagnostics,
                        is_final,
                    );
                }
                if is_final && self.pending_hover_doc_request_id == Some(request_id) {
                    self.clear_pending_hover_doc_request();
                }
            }
            HoverDocOutcome::Empty { is_final } => {
                // No documentation: still show a diagnostic-only tooltip over error spans.
                if !matches_open
                    && !self.has_blocking_hover_overlay()
                    && self.hover_doc_origin_is_active()
                    && let Some(range) = self.pending_hover_doc_range.clone()
                {
                    let diagnostics = self.active_diagnostics_in_range(&range, cx);
                    if !diagnostics.is_empty() {
                        let trigger = self
                            .pending_hover_doc_trigger
                            .unwrap_or(HoverDocTrigger::MouseHover);
                        let anchor_byte = self.pending_hover_doc_anchor_byte.unwrap_or(range.start);
                        self.hover_doc_bounds.set(None);
                        self.hover_doc_card_hovered = false;
                        self.hover_doc_dismiss_epoch = self.hover_doc_dismiss_epoch.wrapping_add(1);
                        self.hover_doc_popup.open_with_diagnostics(
                            request_id,
                            trigger,
                            range,
                            anchor_byte,
                            None,
                            diagnostics,
                            is_final,
                        );
                    }
                }
                if is_final && self.pending_hover_doc_request_id == Some(request_id) {
                    self.clear_pending_hover_doc_request();
                }
            }
        }
        cx.notify();
    }

    /// Triggers (or toggles closed) Quick Documentation at the primary caret (`F1` / `Ctrl+Q`).
    pub(super) fn trigger_quick_doc_at_caret(&mut self, cx: &mut Context<'_, Self>) {
        if self.has_blocking_hover_overlay() {
            return;
        }
        let Some(source_path) = self.active_document_key() else {
            return;
        };
        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        let (snapshot, caret_byte) = {
            let ed = editor.read(cx);
            (ed.snapshot(), ed.state().primary_head())
        };
        let Some(query) = extract_symbol_query(&snapshot, &source_path, caret_byte) else {
            self.close_hover_doc(cx);
            return;
        };
        self.pending_hover_doc_range = Some(query.ident_range.clone());
        if self
            .hover_doc_popup
            .should_toggle_close_for_shortcut(&query.ident_range)
        {
            self.close_hover_doc(cx);
            return;
        }
        self.dispatch_hover_doc_request(
            HoverDocTrigger::Shortcut,
            caret_byte,
            query.ident_range.start,
            cx,
        );
    }

    /// Triggers Quick Documentation after the 300 ms mouse-hover debounce in [`EditorView`].
    pub(super) fn trigger_hover_doc_at(
        &mut self,
        pane: PaneId,
        tab: TabId,
        byte: usize,
        ident_range: &Range<usize>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.has_blocking_hover_overlay() {
            return;
        }
        if self.active_pane != pane {
            return;
        }
        let active_tab = self.panes.get(&pane).and_then(|p| p.tabs.active_tab_id());
        if active_tab != Some(tab) {
            return;
        }
        if self.hover_doc_popup.is_open() && self.hover_doc_popup.ident_range() == Some(ident_range)
        {
            self.hover_doc_dismiss_epoch = self.hover_doc_dismiss_epoch.wrapping_add(1);
            return;
        }
        if self.hover_doc_card_hovered || self.hover_doc_popup.is_menu_open() {
            return;
        }
        self.pending_hover_doc_range = Some(ident_range.clone());
        self.dispatch_hover_doc_request(HoverDocTrigger::MouseHover, byte, ident_range.start, cx);
    }

    fn dispatch_hover_doc_request(
        &mut self,
        trigger: HoverDocTrigger,
        cursor_byte: usize,
        anchor_byte: usize,
        cx: &mut Context<'_, Self>,
    ) {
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

        let snapshot = editor.read(cx).snapshot();
        let source_text = snapshot.text();
        let request_id = self.next_hover_doc_request_id;
        self.next_hover_doc_request_id = self.next_hover_doc_request_id.wrapping_add(1);
        self.pending_hover_doc_request_id = Some(request_id);
        self.pending_hover_doc_trigger = Some(trigger);
        self.pending_hover_doc_anchor_byte = Some(anchor_byte);
        self.hover_doc_origin = Some((self.active_pane, active_tab_id));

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

        if let Some(sink) = self.hover_doc_sink.clone() {
            sink(HoverDocRequest {
                request_id,
                project_root: self.project.root_owned(),
                source_path,
                source_text,
                cursor_byte,
                trigger,
                open_buffers,
                workspace_files,
            });
            return;
        }

        // Standalone shell fallback without host sink: run Level-1 locally.
        let outcome = resolve_local_hover_doc(
            &snapshot,
            &source_path,
            cursor_byte,
            &open_buffers,
            self.project.root(),
            &workspace_files,
        )
        .map_or(HoverDocOutcome::Empty { is_final: true }, |res| {
            HoverDocOutcome::Ready {
                doc: res.doc,
                ident_range: res.ident_range,
                is_final: true,
            }
        });
        self.apply_hover_doc_result(request_id, outcome, cx);
    }

    /// Closes any open Quick Documentation card and cancels pending hover requests/timers.
    pub(super) fn close_hover_doc(&mut self, cx: &mut Context<'_, Self>) {
        self.hover_doc_dismiss_epoch = self.hover_doc_dismiss_epoch.wrapping_add(1);
        self.clear_pending_hover_doc_request();
        self.hover_doc_origin = None;
        self.hover_doc_card_hovered = false;
        self.hover_doc_bounds.set(None);
        if self.hover_doc_popup.close() {
            cx.notify();
        }
    }

    fn clear_pending_hover_doc_request(&mut self) {
        self.pending_hover_doc_range = None;
        self.pending_hover_doc_request_id = None;
        self.pending_hover_doc_trigger = None;
        self.pending_hover_doc_anchor_byte = None;
    }

    fn hover_doc_origin_is_active(&self) -> bool {
        let Some((pane_id, tab_id)) = self.hover_doc_origin else {
            return true;
        };
        self.active_pane == pane_id
            && self
                .panes
                .get(&pane_id)
                .and_then(|p| p.tabs.active_tab_id())
                == Some(tab_id)
    }

    pub(super) fn has_blocking_hover_overlay(&self) -> bool {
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
            || self.quick_fix_popup.is_open()
            || self.context_menu.is_some()
            || self.project_dropdown.is_some()
            || self.project_options_open
    }

    pub(super) fn on_hover_doc_pointer_left(&mut self, cx: &mut Context<'_, Self>) {
        if !self.hover_doc_popup.is_open()
            || self.hover_doc_popup.trigger() != Some(HoverDocTrigger::MouseHover)
        {
            return;
        }
        if self.hover_doc_card_hovered || self.hover_doc_popup.is_menu_open() {
            return;
        }
        self.schedule_hover_doc_dismiss(cx);
    }

    fn on_hover_doc_card_hovered(&mut self, hovered: bool, cx: &mut Context<'_, Self>) {
        self.hover_doc_card_hovered = hovered;
        if hovered {
            self.hover_doc_dismiss_epoch = self.hover_doc_dismiss_epoch.wrapping_add(1);
        } else if self.hover_doc_popup.is_open()
            && self.hover_doc_popup.trigger() == Some(HoverDocTrigger::MouseHover)
            && !self.hover_doc_popup.is_menu_open()
        {
            self.schedule_hover_doc_dismiss(cx);
        }
    }

    fn schedule_hover_doc_dismiss(&mut self, cx: &mut Context<'_, Self>) {
        self.hover_doc_dismiss_epoch = self.hover_doc_dismiss_epoch.wrapping_add(1);
        let epoch = self.hover_doc_dismiss_epoch;
        let delay = Duration::from_millis(HOVER_DOC_DISMISS_DELAY_MS);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            drop(this.update(cx, |shell, cx| {
                if shell.hover_doc_dismiss_epoch == epoch
                    && !shell.hover_doc_card_hovered
                    && !shell.hover_doc_popup.is_menu_open()
                {
                    shell.close_hover_doc(cx);
                }
            }));
        })
        .detach();
    }

    pub(super) fn handle_hover_doc_key_capture(
        &mut self,
        keystroke: &gpui::Keystroke,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.hover_doc_popup.is_open() {
            return false;
        }
        match classify_hover_doc_key(keystroke) {
            HoverKeyOutcome::Close => {
                self.close_hover_doc(cx);
                cx.stop_propagation();
                true
            }
            HoverKeyOutcome::PassThrough => false,
        }
    }

    pub(super) fn handle_hover_doc_outside_click(
        &mut self,
        event: &MouseDownEvent,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.hover_doc_popup.is_open() {
            return;
        }
        let inside = self
            .hover_doc_bounds
            .get()
            .is_some_and(|bounds| bounds.contains(&event.position));
        if !inside {
            self.close_hover_doc(cx);
        }
    }

    fn jump_to_hover_doc_source(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(target) = self
            .hover_doc_popup
            .doc()
            .and_then(|d| d.source_target.clone())
        else {
            return;
        };
        let anchor_byte = self.hover_doc_popup.anchor_byte();
        let origin = self.current_nav_location(cx);
        self.close_hover_doc(cx);

        match target {
            HoverJumpTarget::WorkspaceFile {
                rel_path,
                line,
                column,
            } => {
                if let Some(origin) = origin
                    && (origin.path != rel_path || origin.line != line || origin.column != column)
                {
                    self.nav_history.push(origin);
                }
                self.doc_notice = None;
                self.open_path(&rel_path, Some((line, column)), window, cx);
            }
            HoverJumpTarget::ExternalFile { path, line, column } => {
                if let Some(origin) = origin
                    && (origin.path != path || origin.line != line || origin.column != column)
                {
                    self.nav_history.push(origin);
                }
                self.doc_notice = None;
                self.open_external_read_only_file(path, line, column, window, cx);
            }
            HoverJumpTarget::ExternalFqcn { .. } => {
                self.go_to_definition_at(anchor_byte, window, cx);
            }
        }
        cx.notify();
    }

    fn copy_hover_doc_signature(&mut self, cx: &mut Context<'_, Self>) {
        let Some(sig) = self.hover_doc_popup.doc().map(|d| d.signature.clone()) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(sig));
        self.hover_doc_popup.set_menu_open(false);
        self.set_notice(
            StatusKind::Info,
            "Signature copied to clipboard".to_owned(),
            cx,
        );
        cx.notify();
    }

    fn copy_hover_doc_fqn(&mut self, cx: &mut Context<'_, Self>) {
        let Some(fqcn) = self.hover_doc_popup.doc().and_then(|d| d.fqcn.clone()) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(fqcn));
        self.hover_doc_popup.set_menu_open(false);
        self.set_notice(StatusKind::Info, "FQN copied to clipboard".to_owned(), cx);
        cx.notify();
    }

    #[allow(
        clippy::too_many_lines,
        reason = "single cohesive GPUI element tree for the Quick Documentation card"
    )]
    pub(super) fn render_hover_doc_overlay(&self, cx: &Context<'_, Self>) -> Option<Stateful<Div>> {
        let doc = self.hover_doc_popup.doc();
        let diagnostics = self.hover_doc_popup.diagnostics();
        if doc.is_none() && diagnostics.is_empty() {
            return None;
        }
        let anchor_byte = self.hover_doc_popup.anchor_byte()?;
        let editor = self.active_editor()?.read(cx);
        let caret = editor
            .caret_window_rect_at(anchor_byte)
            .or_else(|| editor.primary_caret_window_rect())?;

        let (est_w, est_h) = estimate_hover_card_size(doc, diagnostics);
        let bounds = compute_hover_popup_bounds(caret, est_w, est_h, self.viewport_px);

        let theme = cx.global::<KovaTheme>();
        let p = ControlPalette::from_theme(theme);
        let elevated = hsla_from_rgba(theme.surfaces().elevated);
        let border_strong = hsla_from_rgba(theme.borders().strong);
        let border_subtle = hsla_from_rgba(theme.borders().subtle);
        let tab_indicator = hsla_from_rgba(theme.borders().tab_indicator);
        let text_secondary = hsla_from_rgba(theme.text().secondary);
        let editor_fg = hsla_from_rgba(theme.editor().foreground);
        let warning_fg = hsla_from_rgba(theme.editor().diagnostic_warning);
        let icon_palette = ProjectIconPalette::from_theme(theme);

        let bounds_slot = Rc::clone(&self.hover_doc_bounds);
        let mut card = div()
            .id("hover-quick-doc-card")
            .absolute()
            .left(px(bounds.x))
            .top(px(bounds.y))
            .min_w(px(HOVER_DOC_MIN_WIDTH_PX.min(bounds.width)))
            .max_w(px(HOVER_DOC_MAX_WIDTH_PX.min(bounds.width)))
            .max_h(px(HOVER_DOC_MAX_HEIGHT_PX))
            .w(px(bounds.width))
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(border_strong)
            .bg(elevated)
            .shadow_lg()
            .occlude()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down(MouseButton::Right, |_: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
            })
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.on_hover_doc_card_hovered(*hovered, cx);
            }))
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

        // Section 0: Diagnostic banner (`KOVA-076`), rendered above the documentation.
        if !diagnostics.is_empty() {
            card = card.child(render_diagnostic_banner(diagnostics, theme));
            if doc.is_some() {
                card = card.child(div().h(px(1.0)).w_full().bg(border_subtle));
            }
        }
        let Some(doc) = doc else {
            return Some(card);
        };

        // Section 1: Package / Container breadcrumb.
        if let Some(pkg) = doc.package_or_container.as_ref().filter(|s| !s.is_empty()) {
            let can_jump = doc.source_target.is_some();
            let mut label = div()
                .id("hover-doc-breadcrumb-link")
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font_family("JetBrains Mono")
                .text_size(px(12.5))
                .text_color(tab_indicator)
                .child(SharedString::from(pkg.clone()));
            if can_jump {
                label = label
                    .cursor_pointer()
                    .hover(gpui::Styled::underline)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.jump_to_hover_doc_source(window, cx);
                    }));
            }
            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(render_package_breadcrumb_icon(text_secondary))
                    .child(label),
            );
        }

        // Section 2: Syntax-highlighted declaration signature.
        let sig_highlights = build_signature_highlights(doc, theme);
        card = card.child(
            div()
                .w_full()
                .font_family("JetBrains Mono")
                .text_size(px(13.0))
                .line_height(px(18.5))
                .text_color(editor_fg)
                .child(StyledText::new(doc.signature.clone()).with_highlights(sig_highlights)),
        );

        // Section 3: Optional Javadoc / KDoc / Markdown body.
        if let Some(jdoc) = doc.javadoc.as_ref().filter(|j| !j.is_empty()) {
            card = card
                .child(div().h(px(1.0)).w_full().bg(border_subtle))
                .child(
                    div()
                        .id("hover-doc-javadoc-scroll")
                        .w_full()
                        .max_h(px(210.0))
                        .overflow_y_scroll()
                        .track_scroll(&self.hover_doc_scroll)
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(render_javadoc_body(jdoc, &p, editor_fg, warning_fg, theme)),
                );
        }

        // Section 4: Footer (Origin + `⋮` button + optional action menu).
        if doc.origin.is_some() || doc.source_target.is_some() {
            let origin_row = match &doc.origin {
                Some(origin) => {
                    let icon = render_origin_icon(origin, &icon_palette, elevated, text_secondary);
                    let label = div()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.5))
                        .text_color(text_secondary)
                        .child(SharedString::from(origin.display_label().to_owned()));
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(icon)
                        .child(label)
                }
                None => div().flex_1(),
            };

            let menu_btn = div()
                .id("hover-doc-more-btn")
                .w(px(18.0))
                .h(px(18.0))
                .flex_none()
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.hover_doc_popup.toggle_menu();
                    cx.notify();
                }))
                .child(render_more_dots_icon(text_secondary));

            let mut footer = div()
                .relative()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(origin_row)
                .child(menu_btn);

            if self.hover_doc_popup.is_menu_open() {
                footer = footer.child(Self::render_hover_doc_action_menu(
                    doc,
                    &p,
                    elevated,
                    border_strong,
                    cx,
                ));
            }

            card = card.child(footer);
        }

        Some(card)
    }

    fn render_hover_doc_action_menu(
        doc: &HoverQuickDoc,
        p: &ControlPalette,
        elevated: Hsla,
        border_strong: Hsla,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let mut menu = div()
            .id("hover-doc-action-menu")
            .absolute()
            .right(px(0.0))
            .bottom(px(22.0))
            .min_w(px(156.0))
            .p(px(4.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(border_strong)
            .bg(elevated)
            .shadow_lg()
            .occlude()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if doc.source_target.is_some() {
            menu = menu.child(
                div()
                    .id("hover-doc-menu-jump")
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .text_size(px(12.0))
                    .text_color(p.text)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.jump_to_hover_doc_source(window, cx);
                    }))
                    .child("Jump to Source"),
            );
        }

        menu = menu.child(
            div()
                .id("hover-doc-menu-copy-sig")
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(4.0))
                .text_size(px(12.0))
                .text_color(p.text)
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.copy_hover_doc_signature(cx);
                }))
                .child("Copy Signature"),
        );

        if doc.fqcn.is_some() {
            menu = menu.child(
                div()
                    .id("hover-doc-menu-copy-fqn")
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .text_size(px(12.0))
                    .text_color(p.text)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.copy_hover_doc_fqn(cx);
                    }))
                    .child("Copy FQN"),
            );
        }

        menu
    }
}

fn build_signature_highlights(
    doc: &HoverQuickDoc,
    theme: &KovaTheme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let syntax = &theme.tokens().syntax;
    let sig_len = doc.signature.len();
    doc.signature_tokens
        .iter()
        .filter(|span| span.range.start < span.range.end && span.range.end <= sig_len)
        .map(|span| {
            let style = match span.kind {
                HoverSignatureTokenKind::Keyword => &syntax.keyword,
                HoverSignatureTokenKind::Type => &syntax.ty,
                HoverSignatureTokenKind::TypeBuiltin => &syntax.type_builtin,
                HoverSignatureTokenKind::Function => &syntax.function,
                HoverSignatureTokenKind::Property => &syntax.property,
                HoverSignatureTokenKind::Parameter => &syntax.parameter,
                HoverSignatureTokenKind::Annotation => &syntax.annotation,
                HoverSignatureTokenKind::Punctuation => &syntax.punctuation,
                HoverSignatureTokenKind::String => &syntax.string,
                HoverSignatureTokenKind::Number => &syntax.number,
            };
            let color = hsla_from_rgba(style.fg);
            (
                span.range.clone(),
                HighlightStyle {
                    color: Some(color),
                    font_weight: style.bold.then_some(FontWeight::BOLD),
                    font_style: style.italic.then_some(FontStyle::Italic),
                    underline: style.underline.then_some(UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(color),
                        wavy: false,
                    }),
                    ..HighlightStyle::default()
                },
            )
        })
        .collect()
}

fn render_javadoc_body(
    jdoc: &HoverJavadoc,
    p: &ControlPalette,
    editor_fg: Hsla,
    warning_fg: Hsla,
    theme: &KovaTheme,
) -> Div {
    let mut body = div().w_full().flex().flex_col().gap(px(6.0));
    let code_bg = hsla_from_rgba(theme.surfaces().hover);

    if let Some(deprecated) = jdoc.deprecated.as_ref().filter(|s| !s.trim().is_empty()) {
        body = body.child(
            div()
                .w_full()
                .flex()
                .items_baseline()
                .gap(px(6.0))
                .text_size(px(12.0))
                .child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::BOLD)
                        .text_color(warning_fg)
                        .child("Deprecated:"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_color(p.text)
                        .child(SharedString::from(deprecated.clone())),
                ),
        );
    }

    let prose = if jdoc.summary.trim().is_empty() {
        jdoc.raw_markdown.as_deref().unwrap_or("")
    } else {
        jdoc.summary.as_str()
    };
    if !prose.trim().is_empty() {
        for para in prose.split("\n\n").filter(|s| !s.trim().is_empty()) {
            let trimmed = para.trim().to_owned();
            let highlights = inline_code_highlights(&trimmed, editor_fg, code_bg);
            body = body.child(
                div()
                    .w_full()
                    .text_size(px(12.5))
                    .line_height(px(17.5))
                    .text_color(p.text)
                    .child(StyledText::new(trimmed).with_highlights(highlights)),
            );
        }
    }

    if !jdoc.params.is_empty() {
        let mut params_col = div().w_full().flex().flex_col().gap(px(3.0));
        params_col = params_col.child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_muted)
                .child("Params:"),
        );
        for (name, desc) in &jdoc.params {
            params_col = params_col.child(render_tag_row(name, desc, p, editor_fg, code_bg));
        }
        body = body.child(params_col);
    }

    if let Some(ret) = jdoc.returns.as_ref().filter(|s| !s.trim().is_empty()) {
        let highlights = inline_code_highlights(ret, editor_fg, code_bg);
        body = body.child(
            div()
                .w_full()
                .flex()
                .items_baseline()
                .gap(px(6.0))
                .text_size(px(12.0))
                .child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_muted)
                        .child("Returns:"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_color(p.text)
                        .child(StyledText::new(ret.clone()).with_highlights(highlights)),
                ),
        );
    }

    if !jdoc.throws.is_empty() {
        let mut throws_col = div().w_full().flex().flex_col().gap(px(3.0));
        throws_col = throws_col.child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_muted)
                .child("Throws:"),
        );
        for (exc, desc) in &jdoc.throws {
            throws_col = throws_col.child(render_tag_row(exc, desc, p, editor_fg, code_bg));
        }
        body = body.child(throws_col);
    }

    body
}

fn render_tag_row(
    name: &str,
    desc: &str,
    p: &ControlPalette,
    editor_fg: Hsla,
    code_bg: Hsla,
) -> Div {
    let desc_owned = desc.to_owned();
    let highlights = inline_code_highlights(&desc_owned, editor_fg, code_bg);
    div()
        .w_full()
        .pl(px(8.0))
        .flex()
        .items_baseline()
        .gap(px(6.0))
        .text_size(px(12.0))
        .child(
            div()
                .flex_none()
                .font_family("JetBrains Mono")
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(editor_fg)
                .child(SharedString::from(name.to_owned())),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .text_color(p.text)
                .child(StyledText::new(desc_owned).with_highlights(highlights)),
        )
}

fn inline_code_highlights(
    text: &str,
    fg_color: Hsla,
    pill_bg: Hsla,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(rel_open) = text[i..].find('`') {
        let start = i + rel_open;
        if let Some(rel_close) = text[start + 1..].find('`') {
            let end = start + 1 + rel_close + 1;
            out.push((
                start..end,
                HighlightStyle {
                    color: Some(fg_color),
                    background_color: Some(pill_bg),
                    ..HighlightStyle::default()
                },
            ));
            i = end;
        } else {
            break;
        }
    }
    out
}

/// Outlined `16×16` package folder icon with a small centered dot (`ref_hover_details.png`).
fn render_package_breadcrumb_icon(color: Hsla) -> AnyElement {
    vector_icon(16.0, 16.0, move |ox, oy, window| {
        paint_folder_outline(ox, oy, window, 1.25, color);
        paint_rounded_rect(window, (ox, oy), (6.9, 7.9, 2.2, 2.2), 1.1, color);
    })
}

fn render_origin_icon(
    origin: &HoverDocOrigin,
    palette: &ProjectIconPalette,
    elevated: Hsla,
    text_secondary: Hsla,
) -> AnyElement {
    match origin {
        HoverDocOrigin::WorkspaceModule { .. } => {
            render_folder_icon(true, palette.folder_stroke, palette.module_badge, elevated)
        }
        HoverDocOrigin::JarArchive { .. } | HoverDocOrigin::BytecodeClass { .. } => {
            render_jar_archive_icon(text_secondary)
        }
        HoverDocOrigin::JdkModule { .. } => render_jdk_module_icon(text_secondary),
    }
}

fn render_jar_archive_icon(color: Hsla) -> AnyElement {
    vector_icon(16.0, 16.0, move |ox, oy, window| {
        stroke_segments(
            window,
            1.2,
            color,
            &[
                &[
                    (3.0, 3.0),
                    (13.0, 3.0),
                    (13.0, 13.0),
                    (3.0, 13.0),
                    (3.0, 3.0),
                ],
                &[(3.0, 6.2), (13.0, 6.2)],
                &[(8.0, 6.2), (8.0, 13.0)],
            ],
            ox,
            oy,
        );
    })
}

fn render_jdk_module_icon(color: Hsla) -> AnyElement {
    vector_icon(16.0, 16.0, move |ox, oy, window| {
        stroke_segments(
            window,
            1.2,
            color,
            &[
                &[
                    (3.0, 3.2),
                    (12.8, 3.2),
                    (12.8, 12.8),
                    (3.0, 12.8),
                    (3.0, 3.2),
                ],
                &[(5.4, 3.2), (5.4, 12.8)],
                &[(7.4, 6.4), (10.8, 6.4)],
                &[(7.4, 9.2), (10.8, 9.2)],
            ],
            ox,
            oy,
        );
    })
}

fn render_more_dots_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        for y in [3.2, 7.0, 10.8] {
            paint_rounded_rect(window, (ox, oy), (6.0, y - 0.9, 1.8, 1.8), 0.9, color);
        }
    })
}

/// Renders the `Error` / `Warning` badges, messages and source/code of the hovered diagnostics.
fn render_diagnostic_banner(diagnostics: &[EditorDiagnostic], theme: &KovaTheme) -> Div {
    let text_secondary = hsla_from_rgba(theme.text().secondary);
    let editor_fg = hsla_from_rgba(theme.editor().foreground);
    let mut banner = div().w_full().flex().flex_col().gap(px(4.0));
    for diagnostic in diagnostics {
        let (label, color) = match diagnostic.severity {
            DiagnosticSeverity::Error => ("Error", theme.editor().diagnostic_error),
            DiagnosticSeverity::Warning => ("Warning", theme.editor().diagnostic_warning),
            DiagnosticSeverity::Info => ("Info", theme.editor().diagnostic_warning),
        };
        let color = hsla_from_rgba(color);
        let source = diagnostic.code.as_ref().map_or_else(
            || diagnostic.source.label().to_owned(),
            |code| format!("{} {code}", diagnostic.source.label()),
        );
        banner = banner.child(
            div()
                .w_full()
                .flex()
                .items_start()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_none()
                        .px(px(5.0))
                        .rounded(px(3.0))
                        .border_1()
                        .border_color(color)
                        .text_color(color)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(12.5))
                        .text_color(editor_fg)
                        .child(SharedString::from(diagnostic.message.clone())),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.0))
                        .text_color(text_secondary)
                        .child(SharedString::from(source)),
                ),
        );
    }
    banner
}
