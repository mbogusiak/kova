//! Headless Quick Documentation popup state machine, sizing/bounds calculator, and key
//! classifier (`KOVA-075`).
//!
//! No GPUI windowing calls live here, so state transitions, stale-response rejection,
//! `Cmd+Hover` collision dismissal, `Esc` key handling, and viewport edge-flipping are
//! 100% unit-tested headless.

use std::ops::Range;

use kova_core::diagnostics::EditorDiagnostic;
use kova_core::hover::{HoverDocTrigger, HoverQuickDoc, HoverSymbolKind};

use crate::editor::completion::{CaretWindowRect, PopupBounds};

/// Delay before mouse-hover triggers Quick Documentation (`~300 ms`).
pub const HOVER_DOC_DELAY_MS: u64 = 300;
/// Grace period before closing the Quick Documentation card after the pointer leaves both
/// the hovered identifier and the card bounds (`~100 ms`).
pub const HOVER_DOC_DISMISS_DELAY_MS: u64 = 100;
/// Minimum Quick Documentation card width in logical pixels.
pub const HOVER_DOC_MIN_WIDTH_PX: f32 = 280.0;
/// Maximum Quick Documentation card width in logical pixels.
pub const HOVER_DOC_MAX_WIDTH_PX: f32 = 640.0;
/// Maximum Quick Documentation card height in logical pixels.
pub const HOVER_DOC_MAX_HEIGHT_PX: f32 = 360.0;
const HOVER_POPUP_VIEWPORT_MARGIN_PX: f32 = 8.0;
const HOVER_POPUP_CARET_GAP_PX: f32 = 4.0;

/// Outcome of handling one keystroke while the Quick Documentation card is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverKeyOutcome {
    /// Dismiss the card (`Esc`) and consume the key.
    Close,
    /// Ignore in the popup controller so normal key handling / editor input proceeds.
    PassThrough,
}

/// Classifies a GPUI [`gpui::Keystroke`] for an open Quick Documentation card (`KOVA-075`).
#[must_use]
pub fn classify_hover_doc_key(keystroke: &gpui::Keystroke) -> HoverKeyOutcome {
    let mods = &keystroke.modifiers;
    let plain = !mods.control && !mods.alt && !mods.platform && !mods.shift;
    if keystroke.key.as_str() == "escape" && plain {
        HoverKeyOutcome::Close
    } else {
        HoverKeyOutcome::PassThrough
    }
}

/// Headless state machine for the floating Quick Documentation card (`KOVA-075`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(
    clippy::large_enum_variant,
    reason = "single active popup instance per WorkspaceShell holds HoverQuickDoc inline"
)]
pub enum HoverPopupState {
    /// Card is closed and no hover debounce timer is pending.
    #[default]
    Closed,
    /// Mouse is resting on `ident_range` waiting for the 300 ms debounce timer.
    PendingHover {
        /// Monotonic hover timer generation.
        epoch: u64,
        /// Hovered identifier UTF-8 byte range in the active buffer.
        ident_range: Range<usize>,
    },
    /// Card is open with resolved documentation and/or diagnostics.
    Open {
        /// Request ID that populated (or is still refining) this card.
        request_id: u64,
        /// How this card was opened (`MouseHover` or `Shortcut`).
        trigger: HoverDocTrigger,
        /// Identifier or diagnostic UTF-8 byte range in the active buffer.
        ident_range: Range<usize>,
        /// Anchor byte offset inside the active buffer (usually `ident_range.start`).
        anchor_byte: usize,
        /// Resolved documentation payload, if available.
        doc: Option<HoverQuickDoc>,
        /// Diagnostics touching the hovered span (`KOVA-076`), rendered at the top of the card.
        diagnostics: Vec<EditorDiagnostic>,
        /// Whether the footer `⋮` action menu is expanded.
        menu_open: bool,
        /// Whether asynchronous LSP enrichment has finished (or was not applicable).
        is_final: bool,
    },
}

impl HoverPopupState {
    /// Creates a closed Quick Documentation popup state.
    #[must_use]
    pub const fn new() -> Self {
        Self::Closed
    }

    /// Returns `true` when the floating Quick Documentation card is currently visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        matches!(self, Self::Open { .. })
    }

    /// Returns `true` when waiting on a pending mouse-hover debounce epoch.
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        matches!(self, Self::PendingHover { .. })
    }

    /// Transitions from `Closed` (or replaces an earlier pending hover) into `PendingHover`.
    /// When a card is already `Open`, keeps it visible until the new hover timer fires or leaves.
    pub fn start_pending(&mut self, epoch: u64, ident_range: Range<usize>) {
        if !self.is_open() {
            *self = Self::PendingHover { epoch, ident_range };
        }
    }

    /// Opens (or replaces) the Quick Documentation card with `doc`.
    pub fn open(
        &mut self,
        request_id: u64,
        trigger: HoverDocTrigger,
        ident_range: Range<usize>,
        anchor_byte: usize,
        doc: HoverQuickDoc,
        is_final: bool,
    ) {
        self.open_with_diagnostics(
            request_id,
            trigger,
            ident_range,
            anchor_byte,
            Some(doc),
            Vec::new(),
            is_final,
        );
    }

    /// Opens (or replaces) the floating hover card with optional Quick Documentation and
    /// diagnostic messages (`KOVA-076`).
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors all HoverPopupState::Open fields cleanly without an intermediate builder"
    )]
    pub fn open_with_diagnostics(
        &mut self,
        request_id: u64,
        trigger: HoverDocTrigger,
        ident_range: Range<usize>,
        anchor_byte: usize,
        doc: Option<HoverQuickDoc>,
        diagnostics: Vec<EditorDiagnostic>,
        is_final: bool,
    ) {
        *self = Self::Open {
            request_id,
            trigger,
            ident_range,
            anchor_byte,
            doc,
            diagnostics,
            menu_open: false,
            is_final,
        };
    }

    /// Merges asynchronous Level-2 (`jdt.ls`) documentation into an already open card for the
    /// same `request_id`. Returns `true` when the card was updated; ignores stale `request_id`s.
    pub fn merge_lsp(&mut self, request_id: u64, incoming: HoverQuickDoc, is_final: bool) -> bool {
        let Self::Open {
            request_id: open_id,
            doc: doc_slot,
            is_final: open_final,
            ..
        } = self
        else {
            return false;
        };
        if *open_id != request_id {
            return false;
        }
        let Some(doc) = doc_slot.as_mut() else {
            *doc_slot = Some(incoming);
            *open_final = is_final;
            return true;
        };
        if let Some(incoming_javadoc) = incoming.javadoc
            && !incoming_javadoc.is_empty()
        {
            doc.javadoc = Some(incoming_javadoc);
        }
        if doc.package_or_container.is_none() {
            doc.package_or_container = incoming.package_or_container;
        }
        if doc.fqcn.is_none() {
            doc.fqcn = incoming.fqcn;
        }
        if doc.origin.is_none() {
            doc.origin = incoming.origin;
        }
        if doc.source_target.is_none() {
            doc.source_target = incoming.source_target;
        }
        if !incoming.signature.is_empty() && should_upgrade_signature(doc, &incoming.signature) {
            doc.signature = incoming.signature;
            doc.signature_tokens = incoming.signature_tokens;
        }
        *open_final = is_final;
        true
    }

    /// Closes the popup (and clears any pending hover). Returns `true` if state was not already `Closed`.
    pub fn close(&mut self) -> bool {
        if matches!(self, Self::Closed) {
            return false;
        }
        *self = Self::Closed;
        true
    }

    /// Returns the active request ID when open.
    #[must_use]
    pub const fn request_id(&self) -> Option<u64> {
        match self {
            Self::Open { request_id, .. } => Some(*request_id),
            Self::Closed | Self::PendingHover { .. } => None,
        }
    }

    /// Returns the trigger that opened the active card, if open.
    #[must_use]
    pub const fn trigger(&self) -> Option<HoverDocTrigger> {
        match self {
            Self::Open { trigger, .. } => Some(*trigger),
            Self::Closed | Self::PendingHover { .. } => None,
        }
    }

    /// Returns the active hovered/documented identifier range when open or pending.
    #[must_use]
    pub const fn ident_range(&self) -> Option<&Range<usize>> {
        match self {
            Self::Open { ident_range, .. } | Self::PendingHover { ident_range, .. } => {
                Some(ident_range)
            }
            Self::Closed => None,
        }
    }

    /// Returns the anchor byte offset when open.
    #[must_use]
    pub const fn anchor_byte(&self) -> Option<usize> {
        match self {
            Self::Open { anchor_byte, .. } => Some(*anchor_byte),
            Self::Closed | Self::PendingHover { .. } => None,
        }
    }

    /// Returns the active [`HoverQuickDoc`] payload when open.
    #[must_use]
    pub const fn doc(&self) -> Option<&HoverQuickDoc> {
        match self {
            Self::Open { doc, .. } => doc.as_ref(),
            Self::Closed | Self::PendingHover { .. } => None,
        }
    }

    /// Returns the diagnostics attached to the open hover card (`KOVA-076`).
    #[must_use]
    pub fn diagnostics(&self) -> &[EditorDiagnostic] {
        match self {
            Self::Open { diagnostics, .. } => diagnostics,
            Self::Closed | Self::PendingHover { .. } => &[],
        }
    }

    /// Returns `true` when the footer `⋮` menu is open.
    #[must_use]
    pub const fn is_menu_open(&self) -> bool {
        matches!(
            self,
            Self::Open {
                menu_open: true,
                ..
            }
        )
    }

    /// Sets whether the footer `⋮` menu is expanded.
    pub fn set_menu_open(&mut self, open: bool) {
        if let Self::Open { menu_open, .. } = self {
            *menu_open = open;
        }
    }

    /// Toggles the footer `⋮` menu when the card is open.
    pub fn toggle_menu(&mut self) {
        if let Self::Open { menu_open, .. } = self {
            *menu_open = !*menu_open;
        }
    }

    /// Returns `true` when no further asynchronous LSP update is pending.
    #[must_use]
    pub const fn is_final(&self) -> bool {
        match self {
            Self::Open { is_final, .. } => *is_final,
            Self::Closed | Self::PendingHover { .. } => true,
        }
    }

    /// Returns `true` when holding the `Go to Definition` modifier (`Cmd` on macOS, `Ctrl` on
    /// Linux/Windows) must immediately dismiss any open Quick Documentation card and suppress
    /// hover timers so `Cmd+Hover` link underlining and `Cmd+Click` remain unobstructed.
    #[must_use]
    pub const fn should_dismiss_for_modifiers(cmd_or_ctrl_held: bool) -> bool {
        cmd_or_ctrl_held
    }

    /// Returns `true` when pressing `F1` / `Ctrl+Q` on `caret_ident_range` should toggle the
    /// already-open card closed instead of re-opening it.
    #[must_use]
    pub fn should_toggle_close_for_shortcut(&self, caret_ident_range: &Range<usize>) -> bool {
        matches!(
            self,
            Self::Open { ident_range, .. } if ident_range == caret_ident_range
        )
    }
}

fn should_upgrade_signature(existing: &HoverQuickDoc, incoming_sig: &str) -> bool {
    if existing.signature.is_empty() || existing.kind == HoverSymbolKind::Unknown {
        return true;
    }
    // Upgrade `var x` local variable declarations when LSP resolves the concrete type.
    if matches!(existing.kind, HoverSymbolKind::LocalVar)
        && existing.signature.trim_start().starts_with("var ")
        && !incoming_sig.trim_start().starts_with("var ")
    {
        return true;
    }
    false
}

/// Estimates the hover card size for optional Quick Documentation plus a diagnostic banner
/// (`KOVA-076`).
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "diagnostic counts and message lengths are small"
)]
pub fn estimate_hover_card_size(
    doc: Option<&HoverQuickDoc>,
    diagnostics: &[EditorDiagnostic],
) -> (f32, f32) {
    let (doc_w, doc_h) = doc.map_or((0.0, 0.0), estimate_hover_doc_size);
    if diagnostics.is_empty() {
        return (doc_w, doc_h);
    }
    let longest = diagnostics
        .iter()
        .map(|d| d.message.chars().count())
        .max()
        .unwrap_or(0);
    let diag_w =
        ((longest as f32) * 7.2 + 120.0).clamp(HOVER_DOC_MIN_WIDTH_PX, HOVER_DOC_MAX_WIDTH_PX);
    let diag_h = (diagnostics.len() as f32) * 24.0 + 20.0;
    let height = if doc.is_some() {
        doc_h + diag_h + 9.0
    } else {
        diag_h
    };
    (doc_w.max(diag_w), height.min(HOVER_DOC_MAX_HEIGHT_PX))
}

/// Estimates an initial `(width, height)` in logical pixels for `doc` so
/// [`compute_hover_popup_bounds`] can anchor and edge-flip the card cleanly.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "text line lengths and counts fit cleanly within f32"
)]
pub fn estimate_hover_doc_size(doc: &HoverQuickDoc) -> (f32, f32) {
    let sig_chars = doc
        .signature
        .lines()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(0);
    let breadcrumb_chars = doc
        .package_or_container
        .as_ref()
        .map_or(0, |p| p.chars().count() + 4);
    let origin_chars = doc
        .origin
        .as_ref()
        .map_or(0, |o| o.display_label().chars().count() + 8);
    let max_chars = sig_chars.max(breadcrumb_chars).max(origin_chars);

    // Monospace ~8.0 px per char + 24 px horizontal padding + small breathing room.
    let raw_width = (max_chars as f32) * 8.1 + 32.0;
    let width = raw_width.clamp(HOVER_DOC_MIN_WIDTH_PX, HOVER_DOC_MAX_WIDTH_PX);

    let inner_chars_per_line = ((width - 24.0) / 8.0).max(24.0);
    let sig_lines = ((doc.signature.chars().count().max(1) as f32) / inner_chars_per_line).ceil();
    let mut height: f32 = 20.0; // vertical padding (10 + 10)
    if doc.package_or_container.is_some() {
        height += 18.0 + 8.0;
    }
    height += sig_lines.max(1.0) * 19.0;
    if let Some(jdoc) = doc.javadoc.as_ref().filter(|j| !j.is_empty()) {
        height += 17.0; // gap + divider + gap
        let summary_chars = if jdoc.summary.is_empty() {
            jdoc.raw_markdown.as_ref().map_or(0, String::len)
        } else {
            jdoc.summary.chars().count()
        };
        let summary_lines = ((summary_chars as f32) / ((width - 24.0) / 7.2).max(24.0)).ceil();
        let extra_rows = jdoc.params.len()
            + jdoc.throws.len()
            + usize::from(jdoc.returns.is_some())
            + usize::from(jdoc.deprecated.is_some());
        height += (summary_lines.max(1.0) + extra_rows as f32) * 18.0 + 8.0;
    }
    if doc.origin.is_some() || doc.source_target.is_some() {
        height += 8.0 + 20.0;
    }

    (width, height.clamp(72.0, HOVER_DOC_MAX_HEIGHT_PX))
}

/// Computes the floating Quick Documentation card bounds anchored below `anchor`, flipping above
/// the line when near the bottom viewport edge and clamping horizontally with an `8 px` margin.
#[must_use]
pub fn compute_hover_popup_bounds(
    anchor: CaretWindowRect,
    content_width: f32,
    content_height: f32,
    viewport_px: (f32, f32),
) -> PopupBounds {
    let (vw, vh) = viewport_px;
    let max_allowed_w = (vw - HOVER_POPUP_VIEWPORT_MARGIN_PX * 2.0).max(160.0);
    let width = content_width
        .clamp(
            HOVER_DOC_MIN_WIDTH_PX.min(max_allowed_w),
            HOVER_DOC_MAX_WIDTH_PX,
        )
        .min(max_allowed_w);
    let max_allowed_h = (vh - HOVER_POPUP_VIEWPORT_MARGIN_PX * 2.0).max(60.0);
    let height = content_height.clamp(60.0, HOVER_DOC_MAX_HEIGHT_PX.min(max_allowed_h));

    let max_x = (vw - width - HOVER_POPUP_VIEWPORT_MARGIN_PX).max(HOVER_POPUP_VIEWPORT_MARGIN_PX);
    let x = anchor.x.clamp(HOVER_POPUP_VIEWPORT_MARGIN_PX, max_x);

    let below_y = anchor.y + anchor.line_height + HOVER_POPUP_CARET_GAP_PX;
    let space_below = vh - HOVER_POPUP_VIEWPORT_MARGIN_PX - below_y;
    let space_above = anchor.y - HOVER_POPUP_CARET_GAP_PX - HOVER_POPUP_VIEWPORT_MARGIN_PX;

    let y = if below_y + height <= vh - HOVER_POPUP_VIEWPORT_MARGIN_PX {
        below_y.max(HOVER_POPUP_VIEWPORT_MARGIN_PX)
    } else if space_above >= height || space_above > space_below {
        (anchor.y - height - HOVER_POPUP_CARET_GAP_PX).max(HOVER_POPUP_VIEWPORT_MARGIN_PX)
    } else {
        below_y.clamp(
            HOVER_POPUP_VIEWPORT_MARGIN_PX,
            (vh - height - HOVER_POPUP_VIEWPORT_MARGIN_PX).max(HOVER_POPUP_VIEWPORT_MARGIN_PX),
        )
    };

    PopupBounds {
        x,
        y,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use kova_core::hover::{HoverDocOrigin, HoverJavadoc, HoverJumpTarget, tokenize_signature};

    use super::*;
    use crate::editor::is_go_to_def_modifiers;

    fn sample_doc(with_javadoc: bool) -> HoverQuickDoc {
        let sig = "public interface CollectedPaymentRepository".to_owned();
        HoverQuickDoc {
            symbol_name: "CollectedPaymentRepository".to_owned(),
            kind: HoverSymbolKind::Interface,
            package_or_container: Some(
                "com.kitopi.api.kitchenmanagement.domain.accounting".to_owned(),
            ),
            fqcn: Some(
                "com.kitopi.api.kitchenmanagement.domain.accounting.CollectedPaymentRepository"
                    .to_owned(),
            ),
            signature_tokens: tokenize_signature(&sig),
            signature: sig,
            javadoc: with_javadoc.then(|| HoverJavadoc {
                summary: "Repository for collected payments.".to_owned(),
                ..HoverJavadoc::default()
            }),
            origin: Some(HoverDocOrigin::WorkspaceModule {
                name: "kitchen-management-api".to_owned(),
                rel_path: PathBuf::from("src/CollectedPaymentRepository.java"),
            }),
            source_target: Some(HoverJumpTarget::WorkspaceFile {
                rel_path: PathBuf::from("src/CollectedPaymentRepository.java"),
                line: 3,
                column: 18,
            }),
        }
    }

    #[test]
    fn state_transitions_open_merge_rejects_stale_and_closes() {
        let mut state = HoverPopupState::new();
        assert!(!state.is_open());
        assert!(!state.is_pending());

        state.start_pending(1, 10..20);
        assert!(state.is_pending());
        assert_eq!(state.ident_range(), Some(&(10..20)));

        state.open(
            42,
            HoverDocTrigger::MouseHover,
            10..20,
            10,
            sample_doc(false),
            false,
        );
        assert!(state.is_open());
        assert!(!state.is_final());
        assert_eq!(state.request_id(), Some(42));
        assert!(state.doc().and_then(|d| d.javadoc.as_ref()).is_none());

        // Stale request_id must be ignored.
        assert!(!state.merge_lsp(41, sample_doc(true), true));
        assert!(state.doc().and_then(|d| d.javadoc.as_ref()).is_none());

        // Matching request_id merges Javadoc and marks final.
        assert!(state.merge_lsp(42, sample_doc(true), true));
        assert!(state.is_final());
        assert_eq!(
            state
                .doc()
                .and_then(|d| d.javadoc.as_ref())
                .map(|j| j.summary.as_str()),
            Some("Repository for collected payments.")
        );

        assert!(state.should_toggle_close_for_shortcut(&(10..20)));
        assert!(!state.should_toggle_close_for_shortcut(&(25..30)));

        state.toggle_menu();
        assert!(state.is_menu_open());

        assert!(state.close());
        assert!(!state.is_open());
        assert!(!state.close());
    }

    #[test]
    fn bounds_anchor_below_flip_above_bottom_and_clamp_horizontally() {
        let anchor = CaretWindowRect {
            x: 120.0,
            y: 100.0,
            line_height: 20.0,
        };
        let bounds = compute_hover_popup_bounds(anchor, 420.0, 120.0, (1440.0, 900.0));
        assert_eq!(bounds.x, 120.0);
        assert_eq!(bounds.y, 124.0);
        assert_eq!(bounds.width, 420.0);
        assert_eq!(bounds.height, 120.0);

        // Near bottom-right corner -> flips above line and shifts left inside 8 px margin.
        let bottom_right = CaretWindowRect {
            x: 1300.0,
            y: 840.0,
            line_height: 20.0,
        };
        let flipped = compute_hover_popup_bounds(bottom_right, 400.0, 140.0, (1440.0, 900.0));
        assert_eq!(flipped.x, 1440.0 - 400.0 - 8.0);
        assert_eq!(flipped.y, 840.0 - 140.0 - 4.0);

        // Width & height are clamped to [280, 640] x [60, 360].
        let clamped = compute_hover_popup_bounds(anchor, 120.0, 900.0, (1440.0, 900.0));
        assert_eq!(clamped.width, HOVER_DOC_MIN_WIDTH_PX);
        assert_eq!(clamped.height, HOVER_DOC_MAX_HEIGHT_PX);
    }

    #[test]
    fn cmd_hover_modifier_collision_dismisses_and_suppresses() {
        let cmd = gpui::Modifiers {
            platform: true,
            ..Default::default()
        };
        let ctrl = gpui::Modifiers {
            control: true,
            ..Default::default()
        };
        assert!(HoverPopupState::should_dismiss_for_modifiers(
            is_go_to_def_modifiers(cmd, true)
        ));
        assert!(HoverPopupState::should_dismiss_for_modifiers(
            is_go_to_def_modifiers(ctrl, false)
        ));
        assert!(!HoverPopupState::should_dismiss_for_modifiers(
            is_go_to_def_modifiers(gpui::Modifiers::default(), true)
        ));
    }

    #[test]
    fn classify_key_closes_only_on_plain_escape() {
        let esc = gpui::Keystroke::parse("escape").unwrap_or_else(|e| panic!("valid key: {e}"));
        let enter = gpui::Keystroke::parse("enter").unwrap_or_else(|e| panic!("valid key: {e}"));
        let cmd_esc =
            gpui::Keystroke::parse("cmd-escape").unwrap_or_else(|e| panic!("valid key: {e}"));
        assert_eq!(classify_hover_doc_key(&esc), HoverKeyOutcome::Close);
        assert_eq!(classify_hover_doc_key(&enter), HoverKeyOutcome::PassThrough);
        assert_eq!(
            classify_hover_doc_key(&cmd_esc),
            HoverKeyOutcome::PassThrough
        );
    }
}
