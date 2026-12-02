//! `KOVA-080`: `F7` / `Shift+F7` navigate Git diff hunks only while a Diff Viewer or Merge
//! Resolver tab is active, and fall back to the debugger's *Step Into* otherwise.
#![allow(clippy::expect_used, reason = "test assertions")]

use std::time::Instant;

use kova_core::{FocusContext, Platform};
use kova_ui::keymap::{
    DebugShellAction, DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction,
    shortcut_stroke,
};

fn ks(source: &str) -> gpui::Keystroke {
    gpui::Keystroke::parse(source).expect("valid keystroke")
}

const fn ctx(diff_viewer_active: bool) -> DispatchContext {
    DispatchContext {
        leaf: FocusContext::Workspace,
        vim_enabled: false,
        editor_read_only: false,
        sql_console_active: false,
        diff_viewer_active,
    }
}

#[test]
fn f7_navigates_diff_only_when_diff_viewer_is_active() {
    let now = Instant::now();
    for platform in [Platform::MacOs, Platform::Linux] {
        let mut layer = KeyDispatchLayer::new(platform);
        let f7 = || shortcut_stroke(&ks("f7")).expect("stroke");
        let shift_f7 = || shortcut_stroke(&ks("shift-f7")).expect("stroke");
        assert_eq!(
            layer.dispatch(f7(), ctx(true), now),
            DispatchOutcome::Action(ShellAction::DiffNextChange),
            "{platform:?}"
        );
        assert_eq!(
            layer.dispatch(shift_f7(), ctx(true), now),
            DispatchOutcome::Action(ShellAction::DiffPrevChange),
            "{platform:?}"
        );
        assert_eq!(
            layer.dispatch(f7(), ctx(false), now),
            DispatchOutcome::Action(ShellAction::Debug(DebugShellAction::StepInto)),
            "{platform:?}"
        );
    }
}

#[test]
fn git_log_shortcut_maps_to_show_git_log() {
    let now = Instant::now();
    for (platform, key) in [
        (Platform::MacOs, "cmd-alt-9"),
        (Platform::Linux, "ctrl-alt-9"),
    ] {
        let mut layer = KeyDispatchLayer::new(platform);
        assert_eq!(
            layer.dispatch(shortcut_stroke(&ks(key)).expect("stroke"), ctx(false), now),
            DispatchOutcome::Action(ShellAction::ShowGitLog),
            "{platform:?}"
        );
    }
}
