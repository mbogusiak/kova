//! Headless Parameter Info tooltip state machine, sizing/bounds calculator, overload highlight
//! helper, and key classifier (`KOVA-077`).
//!
//! No GPUI windowing calls live here, so state transitions, stale-response rejection,
//! active-parameter bolding, caret exit dismissal, `Esc` key handling, and viewport edge-flipping
//! are 100% unit-tested headless.

use std::ops::Range;

use kova_core::parameter_info::ParameterInfoSignature;

use crate::editor::completion::CaretWindowRect;

/// Minimum Parameter Info tooltip width in logical pixels.
pub const PARAMETER_INFO_MIN_WIDTH_PX: f32 = 140.0;
/// Maximum Parameter Info tooltip width in logical pixels (`spec.md` §FR-3).
pub const PARAMETER_INFO_MAX_WIDTH_PX: f32 = 620.0;
/// Maximum Parameter Info tooltip height in logical pixels.
pub const PARAMETER_INFO_MAX_HEIGHT_PX: f32 = 240.0;
/// Horizontal & vertical margin from window viewport edges in logical pixels.
const PARAMETER_INFO_VIEWPORT_MARGIN_PX: f32 = 8.0;
/// Vertical gap between the call line and the tooltip card (leaves space for the pointer arrow).
const PARAMETER_INFO_CARET_GAP_PX: f32 = 6.0;

/// Outcome of handling one keystroke while the Parameter Info tooltip is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterInfoKeyOutcome {
    /// Dismiss the tooltip (`Esc`) and consume the key.
    Close,
    /// Ignore in the tooltip controller so normal typing / shortcuts / navigation proceed.
    PassThrough,
}

/// Classifies a GPUI [`gpui::Keystroke`] for an open Parameter Info tooltip (`KOVA-077`).
#[must_use]
pub fn classify_parameter_info_key(keystroke: &gpui::Keystroke) -> ParameterInfoKeyOutcome {
    let mods = &keystroke.modifiers;
    let plain = !mods.control && !mods.alt && !mods.platform && !mods.shift;
    if keystroke.key.as_str() == "escape" && plain {
        ParameterInfoKeyOutcome::Close
    } else {
        ParameterInfoKeyOutcome::PassThrough
    }
}

/// Placement of the Parameter Info tooltip relative to the call line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterInfoPlacement {
    /// Rendered above the call line with a downward pointer triangle toward `(`.
    Above,
    /// Flipped below the call line near the top viewport edge with an upward pointer triangle.
    Below,
}

/// Computed window bounds and pointer coordinates for the Parameter Info tooltip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParameterInfoBounds {
    /// Left edge in window logical pixels.
    pub x: f32,
    /// Top edge in window logical pixels.
    pub y: f32,
    /// Card width in logical pixels.
    pub width: f32,
    /// Card height in logical pixels.
    pub height: f32,
    /// Placement above or below the call line.
    pub placement: ParameterInfoPlacement,
    /// Horizontal offset of the pointer triangle relative to `x`.
    pub arrow_offset_x: f32,
}

impl ParameterInfoBounds {
    /// Returns `true` when window point `(px_x, px_y)` lies inside the card bounds.
    #[must_use]
    pub fn contains_point(self, px_x: f32, px_y: f32) -> bool {
        px_x >= self.x
            && px_x <= self.x + self.width
            && px_y >= self.y
            && px_y <= self.y + self.height
    }
}

/// Highlight metadata for one overload row in the Parameter Info tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverloadRowHighlight {
    /// Whether the overload has fewer parameters than `active_param_index + 1` (and is not
    /// varargs), so its row must be dimmed (`text().muted`).
    pub is_incompatible: bool,
    /// UTF-8 byte range of the active parameter inside `sig.display` to render in bold.
    pub active_param_range: Option<Range<usize>>,
}

/// Computes whether `sig` is incompatible with `active_param_index` and which parameter byte
/// range should be highlighted in bold (`KOVA-077` §FR-3).
#[must_use]
pub fn overload_row_highlight(
    sig: &ParameterInfoSignature,
    active_param_index: usize,
) -> OverloadRowHighlight {
    if sig.params.is_empty() {
        return OverloadRowHighlight {
            is_incompatible: active_param_index > 0,
            active_param_range: None,
        };
    }
    if active_param_index < sig.params.len() {
        return OverloadRowHighlight {
            is_incompatible: false,
            active_param_range: Some(sig.params[active_param_index].range.clone()),
        };
    }
    if sig.is_varargs {
        return OverloadRowHighlight {
            is_incompatible: false,
            active_param_range: sig.params.last().map(|p| p.range.clone()),
        };
    }
    OverloadRowHighlight {
        is_incompatible: true,
        active_param_range: None,
    }
}

/// Headless state machine for the floating Parameter Info tooltip (`KOVA-077`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ParameterInfoState {
    /// Tooltip is hidden.
    #[default]
    Closed,
    /// Tooltip is visible for the call site anchored at `open_paren_byte`.
    Open {
        /// Request ID that populated (or is still refining) this tooltip.
        request_id: u64,
        /// UTF-8 byte offset of `(` in the active document.
        open_paren_byte: usize,
        /// UTF-8 byte offset of the matching `)`, if present.
        close_paren_byte: Option<usize>,
        /// Anchor byte offset in the active document (`open_paren_byte`).
        anchor_byte: usize,
        /// Candidate overload signatures.
        signatures: Vec<ParameterInfoSignature>,
        /// Currently emphasized overload index in `signatures`.
        active_overload: usize,
        /// 0-based active parameter index (top-level comma count before caret).
        active_param_index: usize,
        /// Whether asynchronous Level-2 (`jdt.ls`) enrichment has finished.
        is_final: bool,
    },
}

impl ParameterInfoState {
    /// Creates a closed Parameter Info state.
    #[must_use]
    pub const fn new() -> Self {
        Self::Closed
    }

    /// Returns `true` when the tooltip is currently open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        matches!(self, Self::Open { .. })
    }

    /// Returns the active request ID when open.
    #[must_use]
    pub const fn request_id(&self) -> Option<u64> {
        match self {
            Self::Open { request_id, .. } => Some(*request_id),
            Self::Closed => None,
        }
    }

    /// Returns the `open_paren_byte` of the anchored call when open.
    #[must_use]
    pub const fn open_paren_byte(&self) -> Option<usize> {
        match self {
            Self::Open {
                open_paren_byte, ..
            } => Some(*open_paren_byte),
            Self::Closed => None,
        }
    }

    /// Returns the optional `close_paren_byte` of the anchored call when open.
    #[must_use]
    pub const fn close_paren_byte(&self) -> Option<usize> {
        match self {
            Self::Open {
                close_paren_byte, ..
            } => *close_paren_byte,
            Self::Closed => None,
        }
    }

    /// Returns the anchor byte offset (`open_paren_byte`) when open.
    #[must_use]
    pub const fn anchor_byte(&self) -> Option<usize> {
        match self {
            Self::Open { anchor_byte, .. } => Some(*anchor_byte),
            Self::Closed => None,
        }
    }

    /// Returns the overload signatures currently displayed (empty when closed).
    #[must_use]
    pub fn signatures(&self) -> &[ParameterInfoSignature] {
        match self {
            Self::Open { signatures, .. } => signatures,
            Self::Closed => &[],
        }
    }

    /// Returns the active overload index (0 when closed).
    #[must_use]
    pub const fn active_overload(&self) -> usize {
        match self {
            Self::Open {
                active_overload, ..
            } => *active_overload,
            Self::Closed => 0,
        }
    }

    /// Returns the 0-based active parameter index (0 when closed).
    #[must_use]
    pub const fn active_param_index(&self) -> usize {
        match self {
            Self::Open {
                active_param_index, ..
            } => *active_param_index,
            Self::Closed => 0,
        }
    }

    /// Returns `true` when no further asynchronous LSP update is pending.
    #[must_use]
    pub const fn is_final(&self) -> bool {
        match self {
            Self::Open { is_final, .. } => *is_final,
            Self::Closed => true,
        }
    }

    /// Opens (or replaces) the Parameter Info tooltip with `signatures`.
    /// Does not open when `signatures` is empty (closes instead).
    #[allow(
        clippy::too_many_arguments,
        reason = "initializes all fields of Open variant directly"
    )]
    pub fn open(
        &mut self,
        request_id: u64,
        open_paren_byte: usize,
        close_paren_byte: Option<usize>,
        signatures: Vec<ParameterInfoSignature>,
        active_overload: Option<usize>,
        active_param_index: usize,
        is_final: bool,
    ) {
        if signatures.is_empty() {
            self.close();
            return;
        }
        let clamped_overload = active_overload.unwrap_or(0).min(signatures.len() - 1);
        *self = Self::Open {
            request_id,
            open_paren_byte,
            close_paren_byte,
            anchor_byte: open_paren_byte,
            signatures,
            active_overload: clamped_overload,
            active_param_index,
            is_final,
        };
    }

    /// Merges asynchronous Level-2 (`jdt.ls` `textDocument/signatureHelp`) signatures into an
    /// already open tooltip matching `request_id`. Ignores stale `request_id`s.
    pub fn merge_lsp(
        &mut self,
        request_id: u64,
        incoming: Vec<ParameterInfoSignature>,
        active_signature: Option<usize>,
        active_param_index: Option<usize>,
        is_final: bool,
    ) -> bool {
        let Self::Open {
            request_id: open_id,
            signatures,
            active_overload,
            active_param_index: open_param_idx,
            is_final: open_final,
            ..
        } = self
        else {
            return false;
        };
        if *open_id != request_id {
            return false;
        }
        if !incoming.is_empty() {
            *signatures = incoming;
            *active_overload = active_signature
                .unwrap_or(*active_overload)
                .min(signatures.len() - 1);
        } else if let Some(sig_idx) = active_signature
            && !signatures.is_empty()
        {
            *active_overload = sig_idx.min(signatures.len() - 1);
        }
        if let Some(param_idx) = active_param_index {
            *open_param_idx = param_idx;
        }
        *open_final = is_final;
        true
    }

    /// Updates `open_paren_byte`, `close_paren_byte`, and `active_param_index` after an edit or
    /// caret movement inside the call. Returns `true` when any field changed.
    pub fn update_active_param(
        &mut self,
        open_paren_byte: usize,
        close_paren_byte: Option<usize>,
        active_param_index: usize,
    ) -> bool {
        let Self::Open {
            open_paren_byte: cur_open,
            close_paren_byte: cur_close,
            anchor_byte,
            active_param_index: cur_param,
            ..
        } = self
        else {
            return false;
        };
        if *cur_open == open_paren_byte
            && *cur_close == close_paren_byte
            && *cur_param == active_param_index
        {
            return false;
        }
        *cur_open = open_paren_byte;
        *anchor_byte = open_paren_byte;
        *cur_close = close_paren_byte;
        *cur_param = active_param_index;
        true
    }

    /// Returns `true` when moving the caret to `caret_byte` exits `open_paren_byte..=close_paren_byte`
    /// (`caret <= open_paren_byte` or `caret > close_paren_byte`), meaning the tooltip must close.
    #[must_use]
    pub fn should_close_at_caret(&self, caret_byte: usize) -> bool {
        match self {
            Self::Open {
                open_paren_byte,
                close_paren_byte,
                ..
            } => {
                caret_byte <= *open_paren_byte
                    || close_paren_byte.is_some_and(|close| caret_byte > close)
            }
            Self::Closed => false,
        }
    }

    /// Cycles the active overload by `delta` with wrap-around. Returns `true` if changed.
    pub fn cycle_overload(&mut self, delta: isize) -> bool {
        let Self::Open {
            signatures,
            active_overload,
            ..
        } = self
        else {
            return false;
        };
        if signatures.len() <= 1 {
            return false;
        }
        let len_isize = isize::try_from(signatures.len()).unwrap_or(isize::MAX);
        let cur = isize::try_from(*active_overload).unwrap_or(0);
        let next = usize::try_from((cur + delta).rem_euclid(len_isize)).unwrap_or(0);
        if next == *active_overload {
            return false;
        }
        *active_overload = next;
        true
    }

    /// Closes the tooltip. Returns `true` if state was `Open`.
    pub fn close(&mut self) -> bool {
        if matches!(self, Self::Closed) {
            return false;
        }
        *self = Self::Closed;
        true
    }
}

/// Estimates an initial `(width, height)` in logical pixels for `signatures` (`JetBrains Mono`
/// `12.5 px`, padding `10 px` × `6 px`, max width `620 px`).
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "signature lengths and overload counts fit cleanly within f32"
)]
pub fn estimate_parameter_info_size(signatures: &[ParameterInfoSignature]) -> (f32, f32) {
    let max_chars = signatures
        .iter()
        .map(|s| s.display.chars().count())
        .max()
        .unwrap_or(15);
    let raw_width = (max_chars as f32) * 7.6 + 24.0;
    let width = raw_width.clamp(PARAMETER_INFO_MIN_WIDTH_PX, PARAMETER_INFO_MAX_WIDTH_PX);

    let chars_per_line = ((width - 22.0) / 7.5).max(16.0);
    let mut total_lines = 0.0_f32;
    for sig in signatures {
        let lines = ((sig.display.chars().count().max(1) as f32) / chars_per_line).ceil();
        total_lines += lines.max(1.0);
    }
    let row_gaps = signatures.len().saturating_sub(1) as f32 * 4.0;
    let height = 14.0 + total_lines * 18.0 + row_gaps;
    (width, height.clamp(30.0, PARAMETER_INFO_MAX_HEIGHT_PX))
}

/// Computes the Parameter Info tooltip bounds anchored above `anchor` (`(` of the call), flipping
/// below the call line when near the top viewport edge and clamping horizontally (`8 px` margin).
#[must_use]
pub fn compute_parameter_info_bounds(
    anchor: CaretWindowRect,
    content_width: f32,
    content_height: f32,
    viewport_px: (f32, f32),
) -> ParameterInfoBounds {
    let (vw, vh) = viewport_px;
    let max_allowed_w = (vw - PARAMETER_INFO_VIEWPORT_MARGIN_PX * 2.0).max(120.0);
    let width = content_width
        .clamp(
            PARAMETER_INFO_MIN_WIDTH_PX.min(max_allowed_w),
            PARAMETER_INFO_MAX_WIDTH_PX,
        )
        .min(max_allowed_w);
    let max_allowed_h = (vh - PARAMETER_INFO_VIEWPORT_MARGIN_PX * 2.0).max(30.0);
    let height = content_height.clamp(30.0, PARAMETER_INFO_MAX_HEIGHT_PX.min(max_allowed_h));

    let max_x =
        (vw - width - PARAMETER_INFO_VIEWPORT_MARGIN_PX).max(PARAMETER_INFO_VIEWPORT_MARGIN_PX);
    let preferred_x = anchor.x - 14.0;
    let x = preferred_x.clamp(PARAMETER_INFO_VIEWPORT_MARGIN_PX, max_x);
    let arrow_offset_x = (anchor.x - x).clamp(12.0, (width - 12.0).max(12.0));

    let above_y = anchor.y - height - PARAMETER_INFO_CARET_GAP_PX;
    let space_above = anchor.y - PARAMETER_INFO_CARET_GAP_PX - PARAMETER_INFO_VIEWPORT_MARGIN_PX;
    let below_y = anchor.y + anchor.line_height + PARAMETER_INFO_CARET_GAP_PX;
    let space_below = vh - PARAMETER_INFO_VIEWPORT_MARGIN_PX - below_y;

    let (y, placement) = if above_y >= PARAMETER_INFO_VIEWPORT_MARGIN_PX {
        (above_y, ParameterInfoPlacement::Above)
    } else if space_below >= height || space_below > space_above {
        let clamped_below = below_y.clamp(
            PARAMETER_INFO_VIEWPORT_MARGIN_PX,
            (vh - height - PARAMETER_INFO_VIEWPORT_MARGIN_PX)
                .max(PARAMETER_INFO_VIEWPORT_MARGIN_PX),
        );
        (clamped_below, ParameterInfoPlacement::Below)
    } else {
        (
            PARAMETER_INFO_VIEWPORT_MARGIN_PX,
            ParameterInfoPlacement::Above,
        )
    };

    ParameterInfoBounds {
        x,
        y,
        width,
        height,
        placement,
        arrow_offset_x,
    }
}

#[cfg(test)]
mod tests {
    use kova_core::parameter_info::parse_signature_params;

    use super::*;

    #[test]
    fn state_transitions_open_merge_update_cycle_and_close_on_exit() {
        let mut state = ParameterInfoState::new();
        assert!(!state.is_open());

        let s1 = parse_signature_params("(T obj)");
        let s2 = parse_signature_params("(T obj, String message)");
        state.open(10, 40, Some(45), vec![s1, s2], Some(0), 0, false);

        assert!(state.is_open());
        assert!(!state.is_final());
        assert_eq!(state.request_id(), Some(10));
        assert_eq!(state.open_paren_byte(), Some(40));
        assert_eq!(state.close_paren_byte(), Some(45));
        assert_eq!(state.active_overload(), 0);
        assert_eq!(state.active_param_index(), 0);

        // Stale request ID is rejected.
        assert!(!state.merge_lsp(
            9,
            vec![parse_signature_params("(String a)")],
            Some(0),
            Some(1),
            true
        ));
        assert_eq!(state.signatures().len(), 2);

        // Matching request ID merges LSP result and marks final.
        let lsp_s1 = parse_signature_params("(String obj)");
        let lsp_s2 = parse_signature_params("(String obj, String message)");
        assert!(state.merge_lsp(10, vec![lsp_s1, lsp_s2], Some(1), Some(0), true));
        assert!(state.is_final());
        assert_eq!(state.active_overload(), 1);
        assert_eq!(state.signatures()[0].display, "String obj");

        // Cycling overload wraps around.
        assert!(state.cycle_overload(1));
        assert_eq!(state.active_overload(), 0);
        assert!(state.cycle_overload(-1));
        assert_eq!(state.active_overload(), 1);

        // Updating active param works; exiting before `(` or past `)` closes.
        assert!(state.update_active_param(40, Some(48), 1));
        assert_eq!(state.active_param_index(), 1);
        assert!(state.should_close_at_caret(40));
        assert!(state.should_close_at_caret(39));
        assert!(!state.should_close_at_caret(41));
        assert!(!state.should_close_at_caret(48));
        assert!(state.should_close_at_caret(49));

        assert!(state.close());
        assert!(!state.is_open());
        assert!(!state.close());
    }

    #[test]
    fn overload_row_highlight_bolds_active_and_dims_incompatible_except_varargs() {
        let one = parse_signature_params("(Object o)");
        let three = parse_signature_params("(T a, T b, Comparator<? super T> c)");
        let varargs = parse_signature_params("(String fmt, Object... args)");
        let empty = parse_signature_params("()");

        // At active_param_index == 1:
        let h_one = overload_row_highlight(&one, 1);
        assert!(h_one.is_incompatible);
        assert_eq!(h_one.active_param_range, None);

        let h_three = overload_row_highlight(&three, 1);
        assert!(!h_three.is_incompatible);
        assert_eq!(
            h_three.active_param_range.map(|r| &three.display[r]),
            Some("T b")
        );

        // Varargs keeps last parameter bold even for index 3!
        let h_varargs = overload_row_highlight(&varargs, 3);
        assert!(!h_varargs.is_incompatible);
        assert_eq!(
            h_varargs.active_param_range.map(|r| &varargs.display[r]),
            Some("Object... args")
        );

        // 0-param is compatible at index 0, incompatible at index 1.
        assert!(!overload_row_highlight(&empty, 0).is_incompatible);
        assert!(overload_row_highlight(&empty, 1).is_incompatible);
    }

    #[test]
    fn bounds_anchor_above_flip_below_top_edge_and_clamp_horizontally() {
        let mid = CaretWindowRect {
            x: 320.0,
            y: 260.0,
            line_height: 20.0,
        };
        let bounds = compute_parameter_info_bounds(mid, 300.0, 44.0, (1440.0, 900.0));
        assert_eq!(bounds.placement, ParameterInfoPlacement::Above);
        assert_eq!(bounds.y, 260.0 - 44.0 - PARAMETER_INFO_CARET_GAP_PX);
        assert!(bounds.contains_point(bounds.x + 10.0, bounds.y + 10.0));

        // Near top edge -> flips below the line.
        let top_edge = CaretWindowRect {
            x: 1400.0,
            y: 18.0,
            line_height: 20.0,
        };
        let flipped = compute_parameter_info_bounds(top_edge, 300.0, 44.0, (1440.0, 900.0));
        assert_eq!(flipped.placement, ParameterInfoPlacement::Below);
        assert_eq!(flipped.y, 18.0 + 20.0 + PARAMETER_INFO_CARET_GAP_PX);
        assert_eq!(
            flipped.x,
            1440.0 - 300.0 - PARAMETER_INFO_VIEWPORT_MARGIN_PX
        );
    }

    #[test]
    fn classify_key_closes_only_on_plain_escape() {
        let esc = gpui::Keystroke::parse("escape").unwrap_or_else(|e| panic!("valid key: {e}"));
        let cmd_p = gpui::Keystroke::parse("cmd-p").unwrap_or_else(|e| panic!("valid key: {e}"));
        let comma = gpui::Keystroke::parse(",").unwrap_or_else(|e| panic!("valid key: {e}"));
        assert_eq!(
            classify_parameter_info_key(&esc),
            ParameterInfoKeyOutcome::Close
        );
        assert_eq!(
            classify_parameter_info_key(&cmd_p),
            ParameterInfoKeyOutcome::PassThrough
        );
        assert_eq!(
            classify_parameter_info_key(&comma),
            ParameterInfoKeyOutcome::PassThrough
        );
    }
}
