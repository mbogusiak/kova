//! Headless *Refactor This...* popup state machine (`Ctrl+T` on macOS, `Ctrl+Alt+Shift+T` on
//! Linux, `KOVA-084`).
//!
//! The rows come from [`kova_core::refactor::refactor_menu`]; this module only owns the open /
//! selected state and the key classification, so it is fully unit-tested without a window.

use kova_core::refactor::{RefactorKind, RefactorMenuItem};

/// Width of the *Refactor This...* popup in logical pixels.
pub const REFACTOR_POPUP_WIDTH_PX: f32 = 320.0;
/// Height of one popup row in logical pixels.
pub const REFACTOR_ROW_HEIGHT_PX: f32 = 26.0;
/// Height of the popup title bar (`Refactor This`).
pub const REFACTOR_HEADER_HEIGHT_PX: f32 = 28.0;
/// Vertical padding around the rows (`top + bottom`).
pub const REFACTOR_LIST_PADDING_Y_PX: f32 = 8.0;

/// Outcome of classifying one keystroke while the popup is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefactorKeyOutcome {
    /// `Esc`: close the popup.
    Close,
    /// `Up` / `Down` / `Ctrl+P` / `Ctrl+N`: move the selection by this many rows.
    Move(isize),
    /// `Enter`: run the selected row.
    Accept,
    /// `1`-`9`: run the row with this zero-based index.
    Choose(usize),
    /// Any other key: close the popup and let the key through.
    PassThrough,
}

/// Classifies a GPUI keystroke for the open *Refactor This...* popup.
#[must_use]
pub fn classify_refactor_key(keystroke: &gpui::Keystroke) -> RefactorKeyOutcome {
    let m = &keystroke.modifiers;
    let key = keystroke.key.as_str();
    let plain = !m.control && !m.alt && !m.platform && !m.shift;
    let ctrl_only = m.control && !m.alt && !m.platform && !m.shift;
    match key {
        "escape" if plain => RefactorKeyOutcome::Close,
        "up" if plain => RefactorKeyOutcome::Move(-1),
        "p" if ctrl_only => RefactorKeyOutcome::Move(-1),
        "down" if plain => RefactorKeyOutcome::Move(1),
        "n" if ctrl_only => RefactorKeyOutcome::Move(1),
        "enter" if plain => RefactorKeyOutcome::Accept,
        _ if plain => key
            .parse::<usize>()
            .ok()
            .filter(|d| (1..=9).contains(d))
            .map_or(RefactorKeyOutcome::PassThrough, |d| {
                RefactorKeyOutcome::Choose(d - 1)
            }),
        _ => RefactorKeyOutcome::PassThrough,
    }
}

/// Result of accepting a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefactorChoice {
    /// Run this refactoring.
    Run(RefactorKind),
    /// The row is disabled; show this reason.
    Disabled(String),
    /// No such row.
    None,
}

/// Open / selected state of the *Refactor This...* popup.
#[derive(Debug, Clone, Default)]
pub struct RefactorPopupState {
    open: bool,
    anchor_byte: usize,
    items: Vec<RefactorMenuItem>,
    selected: usize,
}

impl RefactorPopupState {
    /// Creates a closed popup.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the popup is visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Byte offset the popup is anchored to.
    #[must_use]
    pub const fn anchor_byte(&self) -> usize {
        self.anchor_byte
    }

    /// Rows of the popup.
    #[must_use]
    pub fn items(&self) -> &[RefactorMenuItem] {
        &self.items
    }

    /// Index of the highlighted row.
    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    /// Opens the popup at `anchor_byte`, highlighting the first enabled row.
    pub fn open_with(&mut self, anchor_byte: usize, items: Vec<RefactorMenuItem>) {
        if items.is_empty() {
            self.close();
            return;
        }
        self.selected = items
            .iter()
            .position(RefactorMenuItem::is_enabled)
            .unwrap_or(0);
        self.items = items;
        self.anchor_byte = anchor_byte;
        self.open = true;
    }

    /// Closes the popup and drops its rows.
    pub fn close(&mut self) {
        self.open = false;
        self.items.clear();
        self.selected = 0;
    }

    /// Moves the highlight by `delta` rows with wrap-around, skipping disabled rows when at
    /// least one row is enabled.
    pub fn move_selection(&mut self, delta: isize) {
        let len = self.items.len();
        if len == 0 || delta == 0 {
            return;
        }
        let any_enabled = self.items.iter().any(RefactorMenuItem::is_enabled);
        let step = if delta < 0 { len - 1 } else { 1 };
        for _ in 0..delta.unsigned_abs() {
            let mut next = self.selected;
            for _ in 0..len {
                next = (next + step) % len;
                if !any_enabled || self.items[next].is_enabled() {
                    break;
                }
            }
            self.selected = next;
        }
    }

    /// Resolves the row at `index`.
    #[must_use]
    pub fn choice_at(&self, index: usize) -> RefactorChoice {
        match self.items.get(index) {
            Some(item) => item
                .disabled_reason
                .as_ref()
                .map_or(RefactorChoice::Run(item.kind), |reason| {
                    RefactorChoice::Disabled(format!("{}: {reason}", item.title))
                }),
            None => RefactorChoice::None,
        }
    }

    /// Estimated popup height in logical pixels.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "the popup has at most a handful of rows"
    )]
    pub fn estimated_height(&self) -> f32 {
        (self.items.len().max(1) as f32) * REFACTOR_ROW_HEIGHT_PX
            + REFACTOR_HEADER_HEIGHT_PX
            + REFACTOR_LIST_PADDING_Y_PX
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: RefactorKind, enabled: bool) -> RefactorMenuItem {
        RefactorMenuItem {
            kind,
            title: kind.title(),
            shortcut: kind.shortcut_hint(kova_core::Platform::MacOs),
            disabled_reason: (!enabled).then(|| "nope".to_owned()),
        }
    }

    fn popup() -> RefactorPopupState {
        let mut p = RefactorPopupState::new();
        p.open_with(
            7,
            vec![
                item(RefactorKind::Rename, false),
                item(RefactorKind::ChangeSignature, false),
                item(RefactorKind::IntroduceVariable, true),
                item(RefactorKind::ExtractMethod, false),
                item(RefactorKind::Inline, true),
            ],
        );
        p
    }

    fn ks(s: &str) -> gpui::Keystroke {
        gpui::Keystroke::parse(s).expect("keystroke")
    }

    #[test]
    fn opens_on_first_enabled_row_and_skips_disabled_rows_with_wrap() {
        let mut p = popup();
        assert!(p.is_open());
        assert_eq!(p.anchor_byte(), 7);
        assert_eq!(p.selected(), 2);
        p.move_selection(1);
        assert_eq!(p.selected(), 4);
        p.move_selection(1);
        assert_eq!(p.selected(), 2, "wraps past disabled rows");
        p.move_selection(-1);
        assert_eq!(p.selected(), 4);
        p.close();
        assert!(!p.is_open());
        assert_eq!(p.items().len(), 0);
    }

    #[test]
    fn choice_reports_disabled_reason() {
        let p = popup();
        assert_eq!(
            p.choice_at(2),
            RefactorChoice::Run(RefactorKind::IntroduceVariable)
        );
        assert_eq!(
            p.choice_at(3),
            RefactorChoice::Disabled("Extract Method...: nope".to_owned())
        );
        assert_eq!(p.choice_at(42), RefactorChoice::None);
    }

    #[test]
    fn classifies_navigation_digits_and_other_keys() {
        assert_eq!(
            classify_refactor_key(&ks("escape")),
            RefactorKeyOutcome::Close
        );
        assert_eq!(
            classify_refactor_key(&ks("up")),
            RefactorKeyOutcome::Move(-1)
        );
        assert_eq!(
            classify_refactor_key(&ks("ctrl-n")),
            RefactorKeyOutcome::Move(1)
        );
        assert_eq!(
            classify_refactor_key(&ks("enter")),
            RefactorKeyOutcome::Accept
        );
        assert_eq!(
            classify_refactor_key(&ks("3")),
            RefactorKeyOutcome::Choose(2)
        );
        assert_eq!(
            classify_refactor_key(&ks("0")),
            RefactorKeyOutcome::PassThrough
        );
        assert_eq!(
            classify_refactor_key(&ks("a")),
            RefactorKeyOutcome::PassThrough
        );
        assert_eq!(
            classify_refactor_key(&ks("cmd-3")),
            RefactorKeyOutcome::PassThrough
        );
    }

    #[test]
    fn empty_menu_keeps_popup_closed() {
        let mut p = RefactorPopupState::new();
        p.open_with(0, Vec::new());
        assert!(!p.is_open());
        assert!(p.estimated_height() > REFACTOR_HEADER_HEIGHT_PX);
    }
}
