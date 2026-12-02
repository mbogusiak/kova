//! Headless Quick Fix (`Alt+Enter`) popup state machine, bounds calculator, and edit applicator
//! (`KOVA-081`).
//!
//! Pure over plain Rust data and [`EditorState`] (no GPUI windowing calls), so `Up`/`Down`
//! wrapping, `F1` preview toggling, LSP deduplicated merging, and single-step Undo editing are
//! 100% unit-tested headless.

use kova_buffer::EditOrigin;
use kova_core::quick_fix::{QuickFixItem, QuickFixKind, QuickFixPreview, compose_quick_fix_edits};

use super::completion::{CaretWindowRect, PopupBounds, compute_completion_popup_bounds};
use super::state::EditorState;

/// Default width of the floating Quick Fix popup in logical pixels.
pub const QUICK_FIX_POPUP_WIDTH_PX: f32 = 460.0;
/// Width of the `F1` side preview card in logical pixels.
pub const QUICK_FIX_PREVIEW_WIDTH_PX: f32 = 340.0;
/// Fixed row height in logical pixels.
pub const QUICK_FIX_ROW_HEIGHT_PX: f32 = 26.0;
/// Height of the horizontal divider separating primary fixes from secondary actions.
pub const QUICK_FIX_SEPARATOR_HEIGHT_PX: f32 = 9.0;
/// Height of the footer hint bar (`Press F1 to toggle preview`).
pub const QUICK_FIX_FOOTER_HEIGHT_PX: f32 = 24.0;
/// Vertical padding around the list rows (`top + bottom`).
pub const QUICK_FIX_LIST_PADDING_Y_PX: f32 = 8.0;
/// Maximum number of visible rows before scrolling.
pub const QUICK_FIX_MAX_VISIBLE_ROWS: usize = 10;

const POPUP_VIEWPORT_MARGIN_PX: f32 = 8.0;
const PREVIEW_GAP_PX: f32 = 6.0;

/// Outcome of classifying one keystroke while the Quick Fix popup is open (`KOVA-081`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickFixKeyOutcome {
    /// Dismiss the popup (`Esc`) and consume the key.
    Close,
    /// Move selection by `delta` rows with wrap-around (`Up`/`Down`/`Ctrl+P`/`Ctrl+N`) and consume.
    Move(isize),
    /// Execute the highlighted Quick Fix item (`Enter`) and consume.
    Accept,
    /// Toggle the `F1` side preview card (`F1`) and consume.
    TogglePreview,
    /// Let the key pass through (or close if non-navigation).
    PassThrough,
}

/// Classifies a GPUI [`gpui::Keystroke`] for an open Quick Fix popup (`KOVA-081`).
#[must_use]
pub fn classify_quick_fix_key(keystroke: &gpui::Keystroke) -> QuickFixKeyOutcome {
    let mods = &keystroke.modifiers;
    let key = keystroke.key.as_str();
    let plain = !mods.control && !mods.alt && !mods.platform && !mods.shift;

    if key == "escape" && plain {
        return QuickFixKeyOutcome::Close;
    }
    if (key == "up" && plain)
        || (key == "p" && mods.control && !mods.alt && !mods.platform && !mods.shift)
    {
        return QuickFixKeyOutcome::Move(-1);
    }
    if (key == "down" && plain)
        || (key == "n" && mods.control && !mods.alt && !mods.platform && !mods.shift)
    {
        return QuickFixKeyOutcome::Move(1);
    }
    if key == "enter" && plain {
        return QuickFixKeyOutcome::Accept;
    }
    if key == "f1" && plain {
        return QuickFixKeyOutcome::TogglePreview;
    }
    QuickFixKeyOutcome::PassThrough
}

/// Computes the Quick Fix popup bounds anchored below `caret` (flipping above near bottom edge).
#[must_use]
pub fn compute_quick_fix_popup_bounds(
    caret: CaretWindowRect,
    popup_width: f32,
    popup_height: f32,
    viewport_px: (f32, f32),
) -> PopupBounds {
    compute_completion_popup_bounds(caret, popup_width, popup_height, viewport_px)
}

/// Computes the bounds of the `F1` side preview card next to `popup` (to the right by default,
/// flipping to the left when near the right viewport edge).
#[must_use]
pub fn compute_quick_fix_preview_bounds(
    popup: PopupBounds,
    preview_width: f32,
    preview_height: f32,
    viewport_px: (f32, f32),
) -> PopupBounds {
    let (vw, vh) = viewport_px;
    let width = preview_width.min((vw - POPUP_VIEWPORT_MARGIN_PX * 2.0).max(180.0));
    let height = preview_height.min((vh - POPUP_VIEWPORT_MARGIN_PX * 2.0).max(40.0));

    let right_x = popup.x + popup.width + PREVIEW_GAP_PX;
    let x = if right_x + width <= vw - POPUP_VIEWPORT_MARGIN_PX {
        right_x
    } else {
        let left_x = popup.x - width - PREVIEW_GAP_PX;
        if left_x >= POPUP_VIEWPORT_MARGIN_PX {
            left_x
        } else {
            (vw - width - POPUP_VIEWPORT_MARGIN_PX).max(POPUP_VIEWPORT_MARGIN_PX)
        }
    };

    let max_y = (vh - height - POPUP_VIEWPORT_MARGIN_PX).max(POPUP_VIEWPORT_MARGIN_PX);
    let y = popup.y.clamp(POPUP_VIEWPORT_MARGIN_PX, max_y);

    PopupBounds {
        x,
        y,
        width,
        height,
    }
}

/// Estimates the total pixel height of a Quick Fix popup containing `items`.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "visible quick fix row count (<= 10) fits cleanly in f32"
)]
pub fn estimate_quick_fix_popup_height(items: &[QuickFixItem]) -> f32 {
    let visible_rows = items.len().clamp(1, QUICK_FIX_MAX_VISIBLE_ROWS);
    let has_separator =
        items.iter().any(|i| !i.is_secondary) && items.iter().any(|i| i.is_secondary);
    let sep = if has_separator {
        QUICK_FIX_SEPARATOR_HEIGHT_PX
    } else {
        0.0
    };
    (visible_rows as f32) * QUICK_FIX_ROW_HEIGHT_PX
        + sep
        + QUICK_FIX_LIST_PADDING_Y_PX
        + QUICK_FIX_FOOTER_HEIGHT_PX
}

/// Headless state machine for the floating Quick Fix (`Alt+Enter`) popup (`KOVA-081`).
#[derive(Debug, Clone, Default)]
pub struct QuickFixPopupState {
    open: bool,
    request_id: u64,
    anchor_byte: usize,
    items: Vec<QuickFixItem>,
    selected: usize,
    preview_visible: bool,
}

impl QuickFixPopupState {
    /// Creates a closed Quick Fix popup state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the popup is currently visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Identifier of the request that populated this popup.
    #[must_use]
    pub const fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Buffer byte offset where the popup is anchored.
    #[must_use]
    pub const fn anchor_byte(&self) -> usize {
        self.anchor_byte
    }

    /// All Quick Fix items currently displayed.
    #[must_use]
    pub fn items(&self) -> &[QuickFixItem] {
        &self.items
    }

    /// Index of the highlighted row inside [`Self::items`].
    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    /// Whether the `F1` side preview card is currently toggled on.
    #[must_use]
    pub const fn preview_visible(&self) -> bool {
        self.preview_visible
    }

    /// Toggles the `F1` side preview card.
    pub fn toggle_preview(&mut self) {
        self.preview_visible = !self.preview_visible;
    }

    /// Explicitly sets whether the `F1` side preview card is visible.
    pub fn set_preview_visible(&mut self, visible: bool) {
        self.preview_visible = visible;
    }

    /// Currently highlighted Quick Fix item, if any.
    #[must_use]
    pub fn selected_item(&self) -> Option<&QuickFixItem> {
        self.items.get(self.selected)
    }

    /// Item at `index`, if present.
    #[must_use]
    pub fn item_at(&self, index: usize) -> Option<&QuickFixItem> {
        self.items.get(index)
    }

    /// Preview payload for the currently selected item (if any).
    #[must_use]
    pub fn selected_preview(&self) -> Option<&QuickFixPreview> {
        self.selected_item().and_then(|item| item.preview.as_ref())
    }

    /// Opens the popup with `items` anchored at `anchor_byte` (closes if `items` is empty).
    pub fn open_with(&mut self, request_id: u64, anchor_byte: usize, items: Vec<QuickFixItem>) {
        if items.is_empty() {
            self.close();
            return;
        }
        self.open = true;
        self.request_id = request_id;
        self.anchor_byte = anchor_byte;
        self.items = items;
        self.selected = 0;
    }

    /// Closes the popup and clears its items (preserving nothing across sessions).
    pub fn close(&mut self) {
        self.open = false;
        self.items.clear();
        self.selected = 0;
        self.preview_visible = false;
    }

    /// Moves the selection by `delta` rows with wrap-around across [`Self::items`].
    pub fn move_selection(&mut self, delta: isize) {
        let len = self.items.len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let step = delta.unsigned_abs() % len;
        if delta < 0 {
            self.selected = (self.selected + len - step) % len;
        } else {
            self.selected = (self.selected + step) % len;
        }
    }

    /// Merges asynchronous Level-2 LSP actions into the open popup for `request_id`,
    /// skipping duplicates of existing Level-1 imports/actions and keeping secondary items
    /// grouped after primary items.
    pub fn merge_lsp_items(&mut self, request_id: u64, lsp_items: Vec<QuickFixItem>) {
        if !self.open || self.request_id != request_id || lsp_items.is_empty() {
            return;
        }
        let selected_id = self.selected_item().map(|item| item.id.clone());

        for incoming in lsp_items {
            if self
                .items
                .iter()
                .any(|existing| is_duplicate_quick_fix(existing, &incoming))
            {
                continue;
            }
            if incoming.is_secondary {
                self.items.push(incoming);
            } else {
                let insert_pos = self
                    .items
                    .iter()
                    .position(|item| item.is_secondary)
                    .unwrap_or(self.items.len());
                self.items.insert(insert_pos, incoming);
            }
        }

        if let Some(prev_id) = selected_id
            && let Some(new_idx) = self.items.iter().position(|item| item.id == prev_id)
        {
            self.selected = new_idx;
        } else if self.selected >= self.items.len() {
            self.selected = self.items.len().saturating_sub(1);
        }
    }
}

/// Applies `item.edits` to `state` in one atomic `EditOrigin::Compound` Undo step, updating the
/// caret position (`KOVA-081`). Returns `true` when the buffer changed.
pub fn apply_quick_fix_to_state(state: &mut EditorState, item: &QuickFixItem) -> bool {
    if state.is_read_only() || item.edits.is_empty() {
        return false;
    }
    state.sync_external_edits();
    let snap = state.snapshot();
    let fallback_caret = state.primary_head();
    let composed = compose_quick_fix_edits(&snap, &item.edits, fallback_caret);
    if composed.edits.is_empty() {
        return false;
    }
    let changed = state.apply_edits(&composed.edits, EditOrigin::Compound);
    if changed {
        state.set_caret(composed.caret_after);
    }
    changed
}

fn is_duplicate_quick_fix(existing: &QuickFixItem, incoming: &QuickFixItem) -> bool {
    if existing.id == incoming.id {
        return true;
    }
    let norm_a = existing.title.trim().to_ascii_lowercase();
    let norm_b = incoming.title.trim().to_ascii_lowercase();
    if norm_a == norm_b {
        return true;
    }
    let existing_is_import = matches!(
        existing.kind,
        QuickFixKind::ImportClass
            | QuickFixKind::ImportStaticMethod
            | QuickFixKind::QualifyStaticCall
    );
    let incoming_looks_like_import = matches!(
        incoming.kind,
        QuickFixKind::ImportClass | QuickFixKind::ImportStaticMethod | QuickFixKind::LspCodeAction
    ) && (norm_b.contains("import") || incoming.fqcn.is_some());

    if existing_is_import
        && incoming_looks_like_import
        && let Some(fqcn) = existing.fqcn.as_deref()
    {
        if incoming.fqcn.as_deref() == Some(fqcn) {
            return true;
        }
        if incoming.title.contains(fqcn) {
            return true;
        }
    }
    false
}
