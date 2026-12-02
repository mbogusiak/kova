//! Integration tests for Quick Fix (`Alt+Enter` / `Option+Enter`) (`KOVA-081`):
//!
//! - `Alt+Enter` keymap dispatch on macOS and Linux (`ShellAction::ShowIntentions`)
//! - `QuickFixPopupState` navigation (`Up`/`Down` with wrap-around, `Enter`, `Esc`, `F1` preview toggle)
//! - LSP deduplication on `merge_lsp_items`
//! - Atomic `ImportStaticMethod` and `QualifyStaticCall` application with single-step Undo

#![allow(
    clippy::expect_used,
    reason = "integration test harness aborts on invalid test fixtures"
)]

use std::path::Path;
use std::time::Instant;

use kova_core::quick_fix::{QuickFixCandidate, QuickFixItem, QuickFixKind, QuickFixResolver};
use kova_core::{FocusContext, Platform};
use kova_ui::editor::completion::CaretWindowRect;
use kova_ui::editor::quick_fix::{
    QUICK_FIX_POPUP_WIDTH_PX, QUICK_FIX_PREVIEW_WIDTH_PX, QuickFixKeyOutcome, QuickFixPopupState,
    apply_quick_fix_to_state, classify_quick_fix_key, compute_quick_fix_popup_bounds,
    compute_quick_fix_preview_bounds,
};
use kova_ui::editor::state::EditorState;
use kova_ui::keymap::{
    DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction, is_text_composition,
    shortcut_stroke,
};

fn ks(source: &str) -> gpui::Keystroke {
    gpui::Keystroke::parse(source).expect("valid keystroke")
}

#[test]
fn alt_enter_and_popup_keys_dispatch_correctly() {
    let now = Instant::now();
    for platform in [Platform::MacOs, Platform::Linux] {
        let mut layer = KeyDispatchLayer::new(platform);
        let ctx = DispatchContext {
            leaf: FocusContext::EditorText,
            vim_enabled: false,
            editor_read_only: false,
            sql_console_active: false,
            diff_viewer_active: false,
        };
        let stroke = shortcut_stroke(&ks("alt-enter")).expect("alt-enter stroke");
        assert_eq!(
            layer.dispatch(stroke, ctx, now),
            DispatchOutcome::Action(ShellAction::ShowIntentions)
        );
        assert!(!is_text_composition(&ks("alt-enter"), platform));
    }

    assert_eq!(
        classify_quick_fix_key(&ks("up")),
        QuickFixKeyOutcome::Move(-1)
    );
    assert_eq!(
        classify_quick_fix_key(&ks("down")),
        QuickFixKeyOutcome::Move(1)
    );
    assert_eq!(
        classify_quick_fix_key(&ks("enter")),
        QuickFixKeyOutcome::Accept
    );
    assert_eq!(
        classify_quick_fix_key(&ks("escape")),
        QuickFixKeyOutcome::Close
    );
    assert_eq!(
        classify_quick_fix_key(&ks("f1")),
        QuickFixKeyOutcome::TogglePreview
    );
}

#[test]
fn popup_navigation_wrapping_preview_toggle_and_bounds_flip() {
    let src = "package demo;\n\nclass Service {\n    void run(Object o) {\n        nonNull(o);\n    }\n}\n";
    let editor = EditorState::from_text(src);
    let caret = src.find("nonNull").expect("nonNull") + 2;
    let items = QuickFixResolver::resolve(
        &editor.snapshot(),
        Path::new("Service.java"),
        caret,
        &[],
        &[],
        &[],
    );
    assert!(items.len() >= 4);

    let mut popup = QuickFixPopupState::new();
    popup.open_with(1, caret, items);
    assert!(popup.is_open());
    assert_eq!(popup.selected(), 0);
    assert!(!popup.preview_visible());

    // Wrapping Up from 0 lands on the last item; Down wraps back to 0.
    popup.move_selection(-1);
    assert_eq!(popup.selected(), popup.items().len() - 1);
    popup.move_selection(1);
    assert_eq!(popup.selected(), 0);

    // F1 toggles preview and selected_preview returns the import line.
    popup.toggle_preview();
    assert!(popup.preview_visible());
    let preview = popup
        .selected_preview()
        .expect("preview for ImportStaticMethod");
    assert_eq!(preview.target_line, 3);
    assert!(preview.preview_lines[0].contains("import static java.util.Objects.nonNull;"));

    // Preview card flips to the left when near the right viewport edge.
    let main_bounds = compute_quick_fix_popup_bounds(
        CaretWindowRect {
            x: 700.0,
            y: 120.0,
            line_height: 20.0,
        },
        QUICK_FIX_POPUP_WIDTH_PX,
        180.0,
        (1200.0, 800.0),
    );
    let preview_bounds = compute_quick_fix_preview_bounds(
        main_bounds,
        QUICK_FIX_PREVIEW_WIDTH_PX,
        60.0,
        (1200.0, 800.0),
    );
    assert!(preview_bounds.x < main_bounds.x);

    popup.close();
    assert!(!popup.is_open());
    assert!(!popup.preview_visible());
}

#[test]
fn applies_import_static_and_qualify_static_with_single_step_undo() {
    let src = "\
package demo;

import java.util.List;

class AccountingService {
    void check(Object cmd) {
        nonNull(cmd);
    }
}
";
    let mut editor = EditorState::from_text(src);
    let caret = src.find("nonNull").expect("nonNull") + 2;
    editor.set_caret(caret);

    let candidates = vec![QuickFixCandidate::StaticMethod {
        owner_fqcn: "org.apache.commons.lang3.stream.Streams".to_owned(),
        method_name: "nonNull".to_owned(),
        params_signature: Some("(Object)".to_owned()),
        return_type: Some("boolean".to_owned()),
        priority: 2,
    }];
    let items = QuickFixResolver::resolve(
        &editor.snapshot(),
        Path::new("AccountingService.java"),
        caret,
        &candidates,
        &[],
        &[],
    );

    let import_static = items
        .iter()
        .find(|i| {
            i.kind == QuickFixKind::ImportStaticMethod
                && i.title
                    .contains("org.apache.commons.lang3.stream.Streams.nonNull()")
        })
        .expect("Import static Streams.nonNull()");
    assert!(apply_quick_fix_to_state(&mut editor, import_static));
    let after_import = editor.snapshot().text();
    assert!(
        after_import.contains("import static org.apache.commons.lang3.stream.Streams.nonNull;\n")
    );

    // Single Undo restores original text cleanly.
    assert!(editor.undo());
    assert_eq!(editor.snapshot().text(), src);

    // Qualify static call inserts both `import` and `Streams.nonNull(...)` in one Undo step.
    let qualify = items
        .iter()
        .find(|i| {
            i.kind == QuickFixKind::QualifyStaticCall
                && i.title
                    .contains("org.apache.commons.lang3.stream.Streams.nonNull()")
        })
        .expect("Qualify static call Streams.nonNull()");
    assert!(apply_quick_fix_to_state(&mut editor, qualify));
    let after_qualify = editor.snapshot().text();
    assert!(after_qualify.contains("import org.apache.commons.lang3.stream.Streams;\n"));
    assert!(after_qualify.contains("Streams.nonNull(cmd);"));

    // Single Undo reverts BOTH the import and the qualified call!
    assert!(editor.undo());
    assert_eq!(editor.snapshot().text(), src);
}

#[test]
fn merge_lsp_items_deduplicates_imports_and_keeps_secondary_at_end() {
    let src = "package demo;\n\nclass App {\n    void f(Object o) { nonNull(o); }\n}\n";
    let editor = EditorState::from_text(src);
    let caret = src.find("nonNull").expect("nonNull") + 2;
    let items = QuickFixResolver::resolve(
        &editor.snapshot(),
        Path::new("App.java"),
        caret,
        &[],
        &[],
        &[],
    );

    let mut popup = QuickFixPopupState::new();
    popup.open_with(42, caret, items);
    let initial_len = popup.items().len();

    let lsp_items = vec![
        QuickFixItem {
            id: "lsp:dup_objects".to_owned(),
            kind: QuickFixKind::LspCodeAction,
            title: "Add static import for 'java.util.Objects.nonNull'".to_owned(),
            detail: None,
            fqcn: Some("java.util.Objects.nonNull".to_owned()),
            edits: Vec::new(),
            preview: None,
            is_secondary: false,
            shows_lightbulb: true,
            lsp_action_index: Some(0),
        },
        QuickFixItem {
            id: "lsp:surround_try_catch".to_owned(),
            kind: QuickFixKind::LspCodeAction,
            title: "Surround with try/catch".to_owned(),
            detail: None,
            fqcn: None,
            edits: Vec::new(),
            preview: None,
            is_secondary: false,
            shows_lightbulb: true,
            lsp_action_index: Some(1),
        },
    ];
    popup.merge_lsp_items(42, lsp_items);

    assert_eq!(popup.items().len(), initial_len + 1);
    assert!(
        popup
            .items()
            .iter()
            .any(|i| i.id == "lsp:surround_try_catch")
    );
    assert!(!popup.items().iter().any(|i| i.id == "lsp:dup_objects"));
    // Secondary action stays last.
    assert_eq!(
        popup.items().last().map(|i| i.kind),
        Some(QuickFixKind::AgentContext)
    );
}
