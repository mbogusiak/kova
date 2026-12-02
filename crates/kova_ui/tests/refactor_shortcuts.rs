//! Headless integration tests for *Refactor This...* and the `IntelliJ` refactoring shortcuts
//! (`KOVA-084`): keymap dispatch, local planning without `jdt.ls`, and atomic Undo.

#![allow(
    clippy::expect_used,
    reason = "integration test harness aborts on invalid fixtures"
)]

use std::time::Instant;

use kova_core::navigation::SourceLanguageKind;
use kova_core::refactor::RefactorKind;
use kova_core::{FocusContext, Platform};
use kova_ui::editor::refactor::RefactorPopupState;
use kova_ui::editor::state::EditorState;
use kova_ui::keymap::{
    DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction, shortcut_stroke,
};

const SRC: &str = r#"class Shop {
    int total(int price, int qty) {
        int net = price * qty;
        System.out.println("Total price");
        int gross = net + 10;
        log(gross);
        return gross;
    }
}
"#;

fn dispatch(platform: Platform, shortcut: &str) -> DispatchOutcome {
    let mut layer = KeyDispatchLayer::new(platform);
    let stroke = shortcut_stroke(&gpui::Keystroke::parse(shortcut).expect("keystroke"))
        .expect("mappable shortcut");
    layer.dispatch(
        stroke,
        DispatchContext {
            leaf: FocusContext::EditorText,
            vim_enabled: false,
            editor_read_only: false,
            sql_console_active: false,
            diff_viewer_active: false,
        },
        Instant::now(),
    )
}

fn state_with_selection(needle: &str) -> EditorState {
    let mut state = EditorState::from_text(SRC);
    let start = SRC.find(needle).expect("needle");
    state.set_selection(start, start + needle.len());
    state
}

fn text(state: &EditorState) -> String {
    state.snapshot().text()
}

#[test]
fn refactor_this_shortcut_differs_per_platform() {
    assert_eq!(
        dispatch(Platform::MacOs, "ctrl-t"),
        DispatchOutcome::Action(ShellAction::RefactorThis)
    );
    assert_eq!(
        dispatch(Platform::Linux, "ctrl-alt-shift-t"),
        DispatchOutcome::Action(ShellAction::RefactorThis)
    );
    assert_eq!(
        dispatch(Platform::MacOs, "cmd-alt-m"),
        DispatchOutcome::Action(ShellAction::Refactor(RefactorKind::ExtractMethod))
    );
    assert_eq!(
        dispatch(Platform::Linux, "ctrl-alt-n"),
        DispatchOutcome::Action(ShellAction::Refactor(RefactorKind::Inline))
    );
}

#[test]
fn each_refactoring_is_one_undo_step_and_restores_text_exactly() {
    let cases = [
        (RefactorKind::IntroduceVariable, "price * qty"),
        (RefactorKind::IntroduceConstant, "\"Total price\""),
        (RefactorKind::IntroduceField, "\"Total price\""),
        (
            RefactorKind::ExtractMethod,
            "        int gross = net + 10;\n        log(gross);\n",
        ),
        (RefactorKind::Inline, "net + 10"),
    ];
    for (kind, needle) in cases {
        let mut state = state_with_selection(needle);
        let plan = state
            .plan_refactor(kind, SourceLanguageKind::Java)
            .unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        assert!(state.apply_refactor_plan(&plan), "{kind:?}");
        assert_eq!(text(&state), plan.new_text, "{kind:?}");
        assert_ne!(text(&state), SRC, "{kind:?}");
        assert!(state.undo(), "{kind:?}");
        assert_eq!(
            text(&state),
            SRC,
            "{kind:?}: one undo restores the original"
        );
        assert!(!state.can_undo(), "{kind:?}: no extra history steps");
    }
}

#[test]
fn introduce_variable_selects_every_occurrence_for_in_place_rename() {
    let mut state = state_with_selection("price * qty");
    let plan = state
        .plan_refactor(RefactorKind::IntroduceVariable, SourceLanguageKind::Java)
        .expect("plan");
    assert!(state.apply_refactor_plan(&plan));
    assert_eq!(state.cursor_count(), 2);
    let after = text(&state);
    for sel in state.selections().as_slice() {
        assert_eq!(&after[sel.range()], "value");
    }
    assert!(after.contains("        var value = price * qty;\n        int net = value;\n"));
}

#[test]
fn inline_from_caret_and_read_only_buffers_are_untouched() {
    let mut state = EditorState::from_text(SRC);
    let caret = SRC.find("net + 10").expect("needle") + 1;
    state.set_caret(caret);
    let plan = state
        .plan_refactor(RefactorKind::Inline, SourceLanguageKind::Java)
        .expect("plan");
    assert!(state.apply_refactor_plan(&plan));
    assert!(text(&state).contains("int gross = (price * qty) + 10;"));

    let mut ro = EditorState::from_text(SRC);
    ro.set_read_only(true);
    ro.set_caret(caret);
    let plan = ro
        .plan_refactor(RefactorKind::Inline, SourceLanguageKind::Java)
        .expect("plan");
    assert!(!ro.apply_refactor_plan(&plan));
    assert_eq!(text(&ro), SRC);
}

#[test]
fn refactoring_unsupported_language_reports_reason() {
    let state = state_with_selection("price * qty");
    let err = state
        .plan_refactor(RefactorKind::IntroduceVariable, SourceLanguageKind::Unknown)
        .expect_err("unsupported");
    assert!(err.message().contains("Java and Kotlin"));
}

#[test]
fn popup_menu_comes_from_local_engine_without_language_server() {
    let state = state_with_selection("price * qty");
    let items = state.refactor_menu(SourceLanguageKind::Java, Platform::MacOs);
    let mut popup = RefactorPopupState::new();
    popup.open_with(0, items);
    assert!(popup.is_open());
    let enabled: Vec<RefactorKind> = popup
        .items()
        .iter()
        .filter(|i| i.is_enabled())
        .map(|i| i.kind)
        .collect();
    assert_eq!(
        enabled,
        vec![
            RefactorKind::Rename,
            RefactorKind::IntroduceVariable,
            RefactorKind::IntroduceConstant,
            RefactorKind::IntroduceField,
        ]
    );
    assert_eq!(popup.items()[2].shortcut, "Cmd+Alt+V");
}
