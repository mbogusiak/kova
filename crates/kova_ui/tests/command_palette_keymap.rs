//! Headless integration tests for `KOVA-115`:
//! - `⌘K` (`Cmd+K` / `Ctrl+K`) opens the explicit Command Palette (`ShellAction::OpenCommandPalette`)
//!   reusing the single existing Search Everywhere modal in `SearchScope::Actions`.
//! - `git.commit` remains available through Git / Command Palette and is remapped to `⌘⇧K`
//!   (`Cmd+Shift+K` / `Ctrl+Shift+K`), with zero duplicate bindings.
//! - `⇧⇧` continues to open the existing Search Everywhere (`SearchScope::All`).
//! - `⌘⇧F` (`Cmd+Shift+F` / `Ctrl+Shift+F`) routes to KOVA-106 handoff ONLY when Run/Tests/Debug
//!   has an eligible failure or active/suspended debug state; otherwise it routes to Find in Files.
//! - `⌘1` Files, `⌘9` Git, `⌘6` DB, `⌘4` Run, `⌘5` Debug, `⌘J` Blocked Queue, `⌘N` New Task,
//!   `⌘⇧O`, `⌘B`, `⌘Enter`, and `⌘,` are registered centrally and respect focus context.
//! - Mac and Linux keymaps have zero duplicate effective shortcuts.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests assert exact keymap, routing, and focus-context invariants"
)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use kova_core::builtin_actions::{builtin_action_registry_ref, ids};
use kova_core::keymap::presets::jetbrains_keymap_layer_ref;
use kova_core::{FocusContext, Platform};
use kova_ui::app_menu::menu_key_bindings;
use kova_ui::dock::{DockToolId, FocusedRegion};
use kova_ui::git::commit_panel_keystroke;
use kova_ui::is_run_debug_handoff_eligible;
use kova_ui::keymap::{
    DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction, shortcut_stroke,
};
use kova_ui::search::{
    SearchEntry, SearchEntryKind, SearchEverywhereState, SearchScope, SearchTarget,
};

fn ks(source: &str) -> gpui::Keystroke {
    gpui::Keystroke::parse(source).expect("valid keystroke")
}

fn ctx(leaf: FocusContext) -> DispatchContext {
    DispatchContext {
        leaf,
        vim_enabled: false,
        editor_read_only: false,
        sql_console_active: false,
        diff_viewer_active: false,
    }
}

fn dispatch(
    layer: &mut KeyDispatchLayer,
    source: &str,
    context: DispatchContext,
    run_debug_eligible: bool,
    now: Instant,
) -> DispatchOutcome {
    let stroke = shortcut_stroke(&ks(source)).expect("mappable keystroke");
    layer.dispatch_with_run_debug_context(stroke, context, run_debug_eligible, now)
}

fn trigger_double_shift(
    layer: &mut KeyDispatchLayer,
    leaf: FocusContext,
    t0: Instant,
) -> DispatchOutcome {
    let shift_on = gpui::Modifiers {
        shift: true,
        ..gpui::Modifiers::default()
    };
    let shift_off = gpui::Modifiers::default();
    let context = ctx(leaf);
    assert_eq!(
        layer.dispatch_modifiers_changed(shift_on, false, context, t0),
        DispatchOutcome::Unhandled
    );
    assert_eq!(
        layer.dispatch_modifiers_changed(shift_off, false, context, t0 + Duration::from_millis(30)),
        DispatchOutcome::Unhandled
    );
    assert_eq!(
        layer.dispatch_modifiers_changed(shift_on, false, context, t0 + Duration::from_millis(90)),
        DispatchOutcome::Unhandled
    );
    layer.dispatch_modifiers_changed(shift_off, false, context, t0 + Duration::from_millis(130))
}

#[test]
fn cmd_k_opens_command_palette_and_remaps_commit_to_cmd_shift_k_on_mac_and_linux() {
    let now = Instant::now();
    for (platform, palette_key, commit_key, expected_git_keystroke) in [
        (Platform::MacOs, "cmd-k", "cmd-shift-k", "shift-cmd-k"),
        (Platform::Linux, "ctrl-k", "ctrl-shift-k", "ctrl-shift-k"),
    ] {
        let mut layer = KeyDispatchLayer::new(platform);
        for leaf in [
            FocusContext::Workspace,
            FocusContext::EditorText,
            FocusContext::ProjectTree,
            FocusContext::ToolWindow,
        ] {
            assert_eq!(
                dispatch(&mut layer, palette_key, ctx(leaf), false, now),
                DispatchOutcome::Action(ShellAction::OpenCommandPalette),
                "{platform} {palette_key} in {leaf:?} must open Command Palette"
            );
            assert_eq!(
                dispatch(&mut layer, commit_key, ctx(leaf), false, now),
                DispatchOutcome::Action(ShellAction::ToggleCommitPanel),
                "{platform} {commit_key} in {leaf:?} must open Git Commit"
            );
        }

        // Git Commit keystroke helper mirrors the central preset.
        assert_eq!(commit_panel_keystroke(platform), expected_git_keystroke);

        // Commit remains discoverable in the single SearchEverywhere modal's Actions scope
        // (Command Palette / Find Action) with its documented shortcut hint.
        let keymap_layer = jetbrains_keymap_layer_ref(platform);
        let commit_desc = builtin_action_registry_ref()
            .get_by_str(ids::GIT_COMMIT)
            .expect("git.commit registered");
        let commit_hint = keymap_layer
            .chord_for_action(ids::GIT_COMMIT)
            .map(ToString::to_string)
            .expect("git.commit shortcut hint");
        let entries = vec![SearchEntry {
            kind: SearchEntryKind::Action,
            title: commit_desc.title.clone().into_owned(),
            subtitle: commit_desc.id.as_str().to_owned(),
            match_text: format!("{} {}", commit_desc.title, commit_desc.id),
            icon: SearchEntryKind::Action.default_icon(),
            shortcut_hint: Some(commit_hint),
            target: SearchTarget::Action(ShellAction::ToggleCommitPanel),
        }];

        let mut modal = SearchEverywhereState::new();
        modal.open_with_scope(entries, SearchScope::Actions);
        assert!(modal.is_open());
        assert_eq!(modal.scope(), SearchScope::Actions);
        assert_eq!(modal.hits().len(), 1);
        assert_eq!(
            modal.hits()[0].entry.target,
            SearchTarget::Action(ShellAction::ToggleCommitPanel)
        );
    }
}

#[test]
fn double_shift_preserves_search_everywhere_without_creating_a_second_palette() {
    let t0 = Instant::now();
    for platform in [Platform::MacOs, Platform::Linux] {
        let mut layer = KeyDispatchLayer::new(platform);
        assert_eq!(
            trigger_double_shift(&mut layer, FocusContext::EditorText, t0),
            DispatchOutcome::Action(ShellAction::OpenSearchEverywhere),
            "{platform} double-shift must preserve Search Everywhere"
        );
    }

    // Single modal supports switching between All (Search Everywhere) and Actions (Command Palette).
    let mut modal = SearchEverywhereState::new();
    modal.open(Vec::new());
    assert_eq!(modal.scope(), SearchScope::All);
    modal.open_with_scope(Vec::new(), SearchScope::Actions);
    assert_eq!(modal.scope(), SearchScope::Actions);
}

#[test]
fn run_debug_handoff_eligibility_predicate_gates_on_focus_and_failure_or_debug_state() {
    // 1. Run panel: eligible ONLY on non-zero exit code.
    assert!(is_run_debug_handoff_eligible(
        FocusedRegion::BottomPanel,
        Some(DockToolId::Run),
        Some(1),
        false,
        false,
    ));
    assert!(
        !is_run_debug_handoff_eligible(
            FocusedRegion::BottomPanel,
            Some(DockToolId::Run),
            Some(0),
            false,
            false,
        ),
        "successful run (exit 0) is not an eligible crash handoff state"
    );
    assert!(
        !is_run_debug_handoff_eligible(
            FocusedRegion::BottomPanel,
            Some(DockToolId::Run),
            None,
            false,
            false,
        ),
        "idle/running Run tab without failure is not an eligible crash handoff state"
    );

    // 2. Tests panel: eligible ONLY when test failures exist.
    assert!(is_run_debug_handoff_eligible(
        FocusedRegion::BottomPanel,
        Some(DockToolId::Tests),
        None,
        true,
        false,
    ));
    assert!(!is_run_debug_handoff_eligible(
        FocusedRegion::BottomPanel,
        Some(DockToolId::Tests),
        None,
        false,
        false,
    ));

    // 3. Debug panel: eligible ONLY when debug session is active/suspended.
    assert!(is_run_debug_handoff_eligible(
        FocusedRegion::BottomPanel,
        Some(DockToolId::Debug),
        None,
        false,
        true,
    ));
    assert!(!is_run_debug_handoff_eligible(
        FocusedRegion::BottomPanel,
        Some(DockToolId::Debug),
        None,
        false,
        false,
    ));

    // 4. Outside BottomPanel or on non-Run/Tests/Debug tabs: NEVER eligible.
    assert!(!is_run_debug_handoff_eligible(
        FocusedRegion::ProjectDock,
        Some(DockToolId::Run),
        Some(1),
        true,
        true,
    ));
    assert!(!is_run_debug_handoff_eligible(
        FocusedRegion::BottomPanel,
        Some(DockToolId::Terminal),
        Some(1),
        true,
        true,
    ));
}

#[test]
fn cmd_shift_f_routes_contextually_between_find_in_files_and_handoff_on_mac_and_linux() {
    let now = Instant::now();
    for (platform, chord) in [
        (Platform::MacOs, "cmd-shift-f"),
        (Platform::Linux, "ctrl-shift-f"),
    ] {
        let mut layer = KeyDispatchLayer::new(platform);
        assert_eq!(
            dispatch(&mut layer, chord, ctx(FocusContext::ToolWindow), true, now),
            DispatchOutcome::Action(ShellAction::HandoffToAgent),
            "{platform} {chord} with eligible Run/Debug state must dispatch HandoffToAgent"
        );
        assert_eq!(
            dispatch(&mut layer, chord, ctx(FocusContext::ToolWindow), false, now),
            DispatchOutcome::Action(ShellAction::FindInFiles),
            "{platform} {chord} in idle Run/Debug panel must fall back to FindInFiles"
        );
        assert_eq!(
            dispatch(&mut layer, chord, ctx(FocusContext::EditorText), false, now),
            DispatchOutcome::Action(ShellAction::FindInFiles),
            "{platform} {chord} in EditorText must dispatch FindInFiles"
        );
        assert_eq!(
            dispatch(
                &mut layer,
                chord,
                ctx(FocusContext::SearchEverywhere),
                true,
                now
            ),
            DispatchOutcome::Unhandled,
            "{platform} {chord} must respect SearchEverywhere modal barrier"
        );
    }
}

#[test]
fn workspace_shortcuts_resolve_and_respect_modal_barriers_on_mac_and_linux() {
    let now = Instant::now();

    let mac_workspace_cases = [
        ("cmd-1", ShellAction::ToggleTool(DockToolId::Project)),
        ("cmd-9", ShellAction::ToggleTool(DockToolId::Commit)),
        ("cmd-6", ShellAction::ToggleTool(DockToolId::Database)),
        ("cmd-4", ShellAction::ToggleTool(DockToolId::Run)),
        ("cmd-5", ShellAction::ToggleTool(DockToolId::Debug)),
        ("cmd-j", ShellAction::OpenBlockedQueue),
        ("cmd-n", ShellAction::NewTaskWorktree),
        (
            "cmd-shift-o",
            ShellAction::OpenSearchScope(SearchScope::Files),
        ),
    ];
    let linux_workspace_cases = [
        ("alt-1", ShellAction::ToggleTool(DockToolId::Project)),
        ("alt-9", ShellAction::ToggleTool(DockToolId::Commit)),
        ("alt-6", ShellAction::ToggleTool(DockToolId::Database)),
        ("alt-4", ShellAction::ToggleTool(DockToolId::Run)),
        ("alt-5", ShellAction::ToggleTool(DockToolId::Debug)),
        ("ctrl-j", ShellAction::OpenBlockedQueue),
        ("ctrl-n", ShellAction::NewTaskWorktree),
        (
            "ctrl-shift-o",
            ShellAction::OpenSearchScope(SearchScope::Files),
        ),
    ];

    for (platform, workspace_cases) in [
        (Platform::MacOs, mac_workspace_cases.as_slice()),
        (Platform::Linux, linux_workspace_cases.as_slice()),
    ] {
        let mut layer = KeyDispatchLayer::new(platform);

        // Workspace shortcuts work in Workspace/EditorText and NEVER leak through modal barriers.
        for &(key, expected) in workspace_cases {
            assert_eq!(
                dispatch(&mut layer, key, ctx(FocusContext::Workspace), false, now),
                DispatchOutcome::Action(expected),
                "{platform} {key} in Workspace"
            );
            assert_eq!(
                dispatch(
                    &mut layer,
                    key,
                    ctx(FocusContext::SearchEverywhere),
                    false,
                    now
                ),
                DispatchOutcome::Unhandled,
                "{platform} {key} must not leak through SearchEverywhere modal"
            );
            assert_eq!(
                dispatch(
                    &mut layer,
                    key,
                    ctx(FocusContext::SettingsModal),
                    false,
                    now
                ),
                DispatchOutcome::Unhandled,
                "{platform} {key} must not leak through SettingsModal"
            );
        }
    }
}

#[test]
fn editor_sql_and_global_shortcuts_respect_focus_context_on_mac_and_linux() {
    let now = Instant::now();
    for (platform, goto_decl, sql_exec, settings, palette) in [
        (Platform::MacOs, "cmd-b", "cmd-enter", "cmd-,", "cmd-k"),
        (Platform::Linux, "ctrl-b", "ctrl-enter", "ctrl-,", "ctrl-k"),
    ] {
        let mut layer = KeyDispatchLayer::new(platform);

        // Go to Declaration (`⌘B` / `Ctrl+B`) requires EditorText focus.
        assert_eq!(
            dispatch(
                &mut layer,
                goto_decl,
                ctx(FocusContext::EditorText),
                false,
                now
            ),
            DispatchOutcome::Action(ShellAction::GoToDefinition)
        );
        assert_eq!(
            dispatch(
                &mut layer,
                goto_decl,
                ctx(FocusContext::ProjectTree),
                false,
                now
            ),
            DispatchOutcome::Unhandled
        );

        // Execute SQL (`⌘Enter` / `Ctrl+Enter`) requires EditorText + sql_console_active.
        let sql_ctx = DispatchContext {
            sql_console_active: true,
            ..ctx(FocusContext::EditorText)
        };
        assert_eq!(
            dispatch(&mut layer, sql_exec, sql_ctx, false, now),
            DispatchOutcome::Action(ShellAction::DatabaseExecuteQuery)
        );
        assert_eq!(
            dispatch(
                &mut layer,
                sql_exec,
                ctx(FocusContext::EditorText),
                false,
                now
            ),
            DispatchOutcome::Unhandled
        );

        // Settings (`⌘,` / `Ctrl+,`) and Command Palette (`⌘K` / `Ctrl+K`) are Global.
        for leaf in [
            FocusContext::Workspace,
            FocusContext::EditorText,
            FocusContext::SearchEverywhere,
        ] {
            assert_eq!(
                dispatch(&mut layer, settings, ctx(leaf), false, now),
                DispatchOutcome::Action(ShellAction::OpenSettings)
            );
            assert_eq!(
                dispatch(&mut layer, palette, ctx(leaf), false, now),
                DispatchOutcome::Action(ShellAction::OpenCommandPalette)
            );
        }
    }
}

#[test]
fn menu_key_bindings_have_zero_duplicate_shortcuts_on_mac_and_linux() {
    for platform in [Platform::MacOs, Platform::Linux] {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for binding in menu_key_bindings(platform) {
            let key = binding
                .keystrokes()
                .iter()
                .map(gpui::KeybindingKeystroke::unparse)
                .collect::<Vec<_>>()
                .join(" ");
            let action = binding.action().name().to_owned();
            if let Some(prev) = seen.insert(key.clone(), action.clone()) {
                panic!("duplicate menu key binding `{key}` on {platform}: `{prev}` vs `{action}`");
            }
        }
    }
}
