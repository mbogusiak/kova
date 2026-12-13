//! Integration tests for Double-Shift (`ModifiersChangedEvent`) dispatch and
//! *Search Everywhere* interactivity (`KOVA-050`).

#![allow(
    clippy::expect_used,
    reason = "integration test harness aborts on invalid test fixtures"
)]

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use kova_core::builtin_actions::builtin_action_registry_ref;
use kova_core::{FocusContext, Platform, jetbrains_keymap_layer_ref};
use kova_ui::keymap::{
    DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction, shortcut_stroke,
};
use kova_ui::search::{
    SearchEngine, SearchEntry, SearchEntryKind, SearchEverywhereState, SearchKeyOutcome,
    SearchScope, SearchTarget, char_indices_to_byte_ranges, index_js_ts_project_symbols,
};

fn ks(source: &str) -> gpui::Keystroke {
    gpui::Keystroke::parse(source).expect("valid keystroke")
}

fn ks_char(source: &str, key_char: &str) -> gpui::Keystroke {
    let mut stroke = ks(source);
    stroke.key_char = Some(key_char.to_owned());
    stroke
}

fn tap_shift(
    layer: &mut KeyDispatchLayer,
    ctx: DispatchContext,
    press_at: Instant,
    release_at: Instant,
) -> DispatchOutcome {
    assert_eq!(
        layer.dispatch_modifiers_changed(gpui::Modifiers::shift(), false, ctx, press_at),
        DispatchOutcome::Unhandled
    );
    layer.dispatch_modifiers_changed(gpui::Modifiers::none(), false, ctx, release_at)
}

fn sample_entries() -> Vec<SearchEntry> {
    let mut entries = vec![
        SearchEntry {
            kind: SearchEntryKind::File,
            title: "OrderApp.java".to_owned(),
            subtitle: "src/main/java/dev/kova/demo".to_owned(),
            match_text: "src/main/java/dev/kova/demo/OrderApp.java".to_owned(),
            icon: "F",
            shortcut_hint: None,
            target: SearchTarget::File {
                path: PathBuf::from("src/main/java/dev/kova/demo/OrderApp.java"),
                line: None,
            },
        },
        SearchEntry {
            kind: SearchEntryKind::Class,
            title: "OrderApp".to_owned(),
            subtitle: "Class · OrderApp.java:5".to_owned(),
            match_text: "OrderApp".to_owned(),
            icon: "C",
            shortcut_hint: None,
            target: SearchTarget::Symbol {
                path: Some(PathBuf::from("src/main/java/dev/kova/demo/OrderApp.java")),
                line: 5,
                col: 14,
            },
        },
        SearchEntry {
            kind: SearchEntryKind::Symbol,
            title: "żółćHelper".to_owned(),
            subtitle: "Method · OrderApp.java:18".to_owned(),
            match_text: "żółćHelper".to_owned(),
            icon: "m",
            shortcut_hint: None,
            target: SearchTarget::Symbol {
                path: Some(PathBuf::from("src/main/java/dev/kova/demo/OrderApp.java")),
                line: 18,
                col: 10,
            },
        },
    ];

    let keymap_layer = jetbrains_keymap_layer_ref(Platform::MacOs);
    for desc in builtin_action_registry_ref().iter() {
        let Some(action) = ShellAction::from_action_id(&desc.id) else {
            continue;
        };
        entries.push(SearchEntry {
            kind: SearchEntryKind::Action,
            title: desc.title.clone().into_owned(),
            subtitle: desc.id.as_str().to_owned(),
            match_text: format!("{} {}", desc.title, desc.id),
            icon: "A",
            shortcut_hint: keymap_layer
                .chord_for_action(desc.id.as_str())
                .map(ToString::to_string),
            target: SearchTarget::Action(action),
        });
    }
    entries
}

#[test]
fn double_shift_state_machine_triggers_across_contexts_and_platforms() {
    for platform in [Platform::MacOs, Platform::Linux] {
        for (leaf, vim_enabled) in [
            (FocusContext::EditorText, false),
            (FocusContext::EditorVimNormal, true),
            (FocusContext::EditorVimInsert, true),
            (FocusContext::Terminal, false),
            (FocusContext::ProjectTree, false),
            (FocusContext::SearchEverywhere, false),
        ] {
            let mut layer = KeyDispatchLayer::new(platform);
            let ctx = DispatchContext {
                leaf,
                vim_enabled,
                editor_read_only: false,
                sql_console_active: false,
                diff_viewer_active: false,
            };
            let t0 = Instant::now();

            assert_eq!(
                tap_shift(&mut layer, ctx, t0, t0 + Duration::from_millis(40)),
                DispatchOutcome::Unhandled
            );
            assert_eq!(
                tap_shift(
                    &mut layer,
                    ctx,
                    t0 + Duration::from_millis(120),
                    t0 + Duration::from_millis(180),
                ),
                DispatchOutcome::Action(ShellAction::OpenSearchEverywhere),
                "expected Shift+Shift on {platform:?} in {leaf:?}"
            );
        }
    }
}

#[test]
fn double_shift_never_triggers_for_shift_plus_letter_or_shortcut() {
    let t0 = Instant::now();
    let editor_ctx = DispatchContext {
        leaf: FocusContext::EditorText,
        vim_enabled: false,
        editor_read_only: false,
        sql_console_active: false,
        diff_viewer_active: false,
    };

    // Shift↓ -> KeyDown('A') -> Shift↑ -> Shift↓ -> Shift↑ must NOT trigger (only 1 clean tap).
    let mut layer = KeyDispatchLayer::new(Platform::MacOs);
    assert_eq!(
        layer.dispatch_modifiers_changed(gpui::Modifiers::shift(), false, editor_ctx, t0),
        DispatchOutcome::Unhandled
    );
    layer.cancel_modifier_tap();
    let shift_a = shortcut_stroke(&ks_char("shift-a", "A")).expect("shift+a stroke");
    assert_eq!(
        layer.dispatch(shift_a, editor_ctx, t0 + Duration::from_millis(20)),
        DispatchOutcome::Unhandled
    );
    assert_eq!(
        layer.dispatch_modifiers_changed(
            gpui::Modifiers::none(),
            false,
            editor_ctx,
            t0 + Duration::from_millis(40),
        ),
        DispatchOutcome::Unhandled
    );
    assert_eq!(
        tap_shift(
            &mut layer,
            editor_ctx,
            t0 + Duration::from_millis(90),
            t0 + Duration::from_millis(130),
        ),
        DispatchOutcome::Unhandled
    );

    // Cmd+Shift+O shortcut followed by a single Shift tap must NOT trigger.
    let mut layer = KeyDispatchLayer::new(Platform::MacOs);
    layer.dispatch_modifiers_changed(gpui::Modifiers::command_shift(), false, editor_ctx, t0);
    layer.cancel_modifier_tap();
    layer.dispatch_modifiers_changed(
        gpui::Modifiers::none(),
        false,
        editor_ctx,
        t0 + Duration::from_millis(40),
    );
    assert_eq!(
        tap_shift(
            &mut layer,
            editor_ctx,
            t0 + Duration::from_millis(80),
            t0 + Duration::from_millis(120),
        ),
        DispatchOutcome::Unhandled
    );
}

#[test]
fn search_everywhere_modal_filters_files_with_line_suffix_and_opens() {
    let mut modal = SearchEverywhereState::new();
    modal.open(sample_entries());
    assert!(modal.is_open());
    assert_ne!(modal.hits().len(), 0);

    for (source, ch) in [
        ("o", "O"),
        ("r", "r"),
        ("d", "d"),
        ("e", "e"),
        ("r", "r"),
        ("a", "A"),
        ("p", "p"),
        ("p", "p"),
        (":", ":"),
        ("4", "4"),
        ("2", "2"),
    ] {
        assert_eq!(
            modal.handle_key(&ks_char(source, ch)),
            SearchKeyOutcome::Consumed
        );
    }
    assert_eq!(modal.query().text(), "OrderApp:42");
    assert_eq!(modal.hits().len(), 2);

    assert_eq!(
        modal.handle_key(&ks_char("tab", "\t")),
        SearchKeyOutcome::Consumed
    );
    assert_eq!(modal.scope(), SearchScope::Classes);
    assert_eq!(
        modal.handle_key(&ks_char("tab", "\t")),
        SearchKeyOutcome::Consumed
    );
    assert_eq!(modal.scope(), SearchScope::Files);
    assert_eq!(modal.hits().len(), 1);
    assert_eq!(modal.hits()[0].entry.title, "OrderApp.java");
    assert_eq!(
        modal.hits()[0].entry.target,
        SearchTarget::File {
            path: PathBuf::from("src/main/java/dev/kova/demo/OrderApp.java"),
            line: Some(42),
        }
    );
    let highlight_ranges = char_indices_to_byte_ranges(
        &modal.hits()[0].entry.title,
        &modal.hits()[0].matched_char_indices,
    );
    assert_ne!(highlight_ranges.len(), 0);

    assert_eq!(
        modal.handle_key(&ks_char("enter", "\n")),
        SearchKeyOutcome::Activate {
            index: 0,
            split: false,
        }
    );
}

#[test]
fn search_everywhere_modal_supports_option_chars_actions_and_escape() {
    let mut modal = SearchEverywhereState::new();
    modal.open(sample_entries());

    // Switch to Symbols and type Polish `ż` via Option+z.
    for _ in 0..3 {
        assert_eq!(
            modal.handle_key(&ks_char("tab", "\t")),
            SearchKeyOutcome::Consumed
        );
    }
    assert_eq!(modal.scope(), SearchScope::Symbols);
    assert_eq!(
        modal.handle_key(&ks_char("alt-z", "ż")),
        SearchKeyOutcome::Consumed
    );
    assert_eq!(modal.hits().len(), 1);
    assert_eq!(modal.hits()[0].entry.title, "żółćHelper");
    let utf8_ranges = char_indices_to_byte_ranges(
        &modal.hits()[0].entry.title,
        &modal.hits()[0].matched_char_indices,
    );
    assert_eq!(
        utf8_ranges
            .iter()
            .map(|r| &modal.hits()[0].entry.title[r.clone()])
            .collect::<Vec<_>>(),
        vec!["ż"]
    );

    // Clear with Cmd+Backspace, switch to Actions, type "toggle vim", and activate.
    assert_eq!(
        modal.handle_key(&ks("cmd-backspace")),
        SearchKeyOutcome::Consumed
    );
    assert_eq!(modal.query().text(), "");
    assert_eq!(
        modal.handle_key(&ks_char("tab", "\t")),
        SearchKeyOutcome::Consumed
    );
    assert_eq!(modal.scope(), SearchScope::Actions);
    for (src, ch) in [
        ("t", "t"),
        ("o", "o"),
        ("g", "g"),
        ("g", "g"),
        ("l", "l"),
        ("e", "e"),
        ("space", " "),
        ("v", "v"),
        ("i", "i"),
        ("m", "m"),
    ] {
        assert_eq!(
            modal.handle_key(&ks_char(src, ch)),
            SearchKeyOutcome::Consumed
        );
    }
    assert_ne!(modal.hits().len(), 0);
    assert_eq!(
        modal.hits()[0].entry.target,
        SearchTarget::Action(ShellAction::ToggleVimMode)
    );
    assert_eq!(
        modal.handle_key(&ks_char("enter", "\n")),
        SearchKeyOutcome::Activate {
            index: 0,
            split: false,
        }
    );

    assert_eq!(modal.handle_key(&ks("escape")), SearchKeyOutcome::Close);
    modal.close();
    assert!(!modal.is_open());
    assert_eq!(modal.hits().len(), 0);
    assert_eq!(modal.query().text(), "");
}

fn case_search_entries() -> Vec<SearchEntry> {
    let mut entries = sample_entries();
    entries.extend([
        SearchEntry {
            kind: SearchEntryKind::Class,
            title: "WebClientProcessor".to_owned(),
            subtitle: "Class · WebClientProcessor.java:1".to_owned(),
            match_text: "WebClientProcessor".to_owned(),
            icon: "C",
            shortcut_hint: None,
            target: SearchTarget::Symbol {
                path: Some(PathBuf::from(
                    "src/main/java/com/kitopi/WebClientProcessor.java",
                )),
                line: 1,
                col: 1,
            },
        },
        SearchEntry {
            kind: SearchEntryKind::Class,
            title: "webClientProcessor".to_owned(),
            subtitle: "Class · webClientProcessor.java:1".to_owned(),
            match_text: "webClientProcessor".to_owned(),
            icon: "C",
            shortcut_hint: None,
            target: SearchTarget::Symbol {
                path: Some(PathBuf::from(
                    "src/main/java/com/kitopi/webClientProcessor.java",
                )),
                line: 1,
                col: 1,
            },
        },
        SearchEntry {
            kind: SearchEntryKind::File,
            title: "WebClientProcessor.java".to_owned(),
            subtitle: "src/main/java/com/kitopi".to_owned(),
            match_text: "src/main/java/com/kitopi/WebClientProcessor.java".to_owned(),
            icon: "F",
            shortcut_hint: None,
            target: SearchTarget::File {
                path: PathBuf::from("src/main/java/com/kitopi/WebClientProcessor.java"),
                line: None,
            },
        },
        SearchEntry {
            kind: SearchEntryKind::File,
            title: "web_client_processor.rs".to_owned(),
            subtitle: "crates/kova_ui/src".to_owned(),
            match_text: "crates/kova_ui/src/web_client_processor.rs".to_owned(),
            icon: "F",
            shortcut_hint: None,
            target: SearchTarget::File {
                path: PathBuf::from("crates/kova_ui/src/web_client_processor.rs"),
                line: None,
            },
        },
        SearchEntry {
            kind: SearchEntryKind::Symbol,
            title: "webClientProcessor".to_owned(),
            subtitle: "Method · WebClientProcessor.java:12".to_owned(),
            match_text: "webClientProcessor".to_owned(),
            icon: "m",
            shortcut_hint: None,
            target: SearchTarget::Symbol {
                path: Some(PathBuf::from(
                    "src/main/java/com/kitopi/WebClientProcessor.java",
                )),
                line: 12,
                col: 10,
            },
        },
    ]);
    entries
}

fn type_shift_letters(modal: &mut SearchEverywhereState, letters: &str) {
    for ch in letters.chars() {
        assert_eq!(
            modal.handle_key(&ks(&format!("shift-{}", ch.to_ascii_lowercase()))),
            SearchKeyOutcome::Consumed
        );
    }
}

#[test]
fn typing_uppercase_sequences_with_shift_never_triggers_double_shift_and_filters_all_scopes() {
    let t0 = Instant::now();
    let search_ctx = DispatchContext {
        leaf: FocusContext::SearchEverywhere,
        vim_enabled: false,
        editor_read_only: false,
        sql_console_active: false,
        diff_viewer_active: false,
    };

    let entries = case_search_entries();
    let mut layer = KeyDispatchLayer::new(Platform::MacOs);
    let mut modal = SearchEverywhereState::new();
    modal.open(entries.clone());

    // Sequence 1: Shift↓ -> W -> Shift↑ -> Shift↓ -> C -> Shift↑ (repeated Shift taps interleaved
    // with uppercase typing must NEVER trigger OpenSearchEverywhere / scope switch).
    for (idx, stroke) in [ks("shift-w"), ks("shift-c")].into_iter().enumerate() {
        let base = t0 + Duration::from_millis(u64::try_from(idx).unwrap_or(0) * 80);
        assert_eq!(
            layer.dispatch_modifiers_changed(gpui::Modifiers::shift(), false, search_ctx, base),
            DispatchOutcome::Unhandled
        );
        layer.cancel_modifier_tap();
        assert_eq!(modal.handle_key(&stroke), SearchKeyOutcome::Consumed);
        assert_eq!(
            layer.dispatch_modifiers_changed(
                gpui::Modifiers::none(),
                false,
                search_ctx,
                base + Duration::from_millis(25),
            ),
            DispatchOutcome::Unhandled
        );
    }
    assert_eq!(modal.scope(), SearchScope::All);
    assert_eq!(modal.query().text(), "WC");

    // Sequence 2: Shift↓ -> W -> C -> P -> Shift↑ (continuous Shift held across WCP).
    assert_eq!(
        modal.handle_key(&ks("cmd-backspace")),
        SearchKeyOutcome::Consumed
    );
    let seq2_start = t0 + Duration::from_millis(300);
    assert_eq!(
        layer.dispatch_modifiers_changed(gpui::Modifiers::shift(), false, search_ctx, seq2_start),
        DispatchOutcome::Unhandled
    );
    for stroke in [ks("shift-w"), ks("shift-c"), ks("shift-p")] {
        layer.cancel_modifier_tap();
        assert_eq!(modal.handle_key(&stroke), SearchKeyOutcome::Consumed);
    }
    assert_eq!(
        layer.dispatch_modifiers_changed(
            gpui::Modifiers::none(),
            false,
            search_ctx,
            seq2_start + Duration::from_millis(90),
        ),
        DispatchOutcome::Unhandled
    );
    assert_eq!(modal.scope(), SearchScope::All);
    assert_eq!(modal.query().text(), "WCP");
    for expected in [
        "WebClientProcessor",
        "WebClientProcessor.java",
        "webClientProcessor",
        "web_client_processor.rs",
    ] {
        assert!(
            modal.hits().iter().any(|h| h.entry.title == expected),
            "All scope WCP should include {expected}"
        );
    }

    // Check Classes, Files, Symbols tabs with WCP query.
    assert_eq!(modal.handle_key(&ks("tab")), SearchKeyOutcome::Consumed);
    assert_eq!(modal.scope(), SearchScope::Classes);
    assert_eq!(modal.hits()[0].entry.title, "WebClientProcessor");

    assert_eq!(modal.handle_key(&ks("tab")), SearchKeyOutcome::Consumed);
    assert_eq!(modal.scope(), SearchScope::Files);
    assert!(
        modal
            .hits()
            .iter()
            .any(|h| h.entry.title == "WebClientProcessor.java")
    );
    assert!(
        modal
            .hits()
            .iter()
            .any(|h| h.entry.title == "web_client_processor.rs")
    );

    assert_eq!(modal.handle_key(&ks("tab")), SearchKeyOutcome::Consumed);
    assert_eq!(modal.scope(), SearchScope::Symbols);
    assert_eq!(modal.hits()[0].entry.title, "webClientProcessor");
}

#[test]
fn typing_uppercase_without_key_char_filters_actions_and_all_scopes() {
    let entries = case_search_entries();
    let mut modal = SearchEverywhereState::new();
    modal.open(entries.clone());

    modal.set_scope(SearchScope::Actions);
    type_shift_letters(&mut modal, "settings");
    assert_eq!(modal.query().text(), "SETTINGS");
    assert!(
        modal
            .hits()
            .iter()
            .any(|h| h.entry.target == SearchTarget::Action(ShellAction::OpenSettings))
    );

    modal.open(entries);
    type_shift_letters(&mut modal, "webclientpr");
    assert_eq!(modal.query().text(), "WEBCLIENTPR");
    assert!(
        modal
            .hits()
            .iter()
            .any(|h| h.entry.title == "WebClientProcessor")
    );
    assert!(
        modal
            .hits()
            .iter()
            .any(|h| h.entry.title == "WebClientProcessor.java")
    );
}

#[test]
fn indexes_and_searches_react_components_hooks_and_ts_symbols_across_open_and_disk_files() {
    let temp_root =
        std::env::temp_dir().join(format!("kova_132_search_symbols_{}", std::process::id()));
    drop(std::fs::remove_dir_all(&temp_root));
    let src_dir = temp_root.join("src");
    let hooks_dir = src_dir.join("hooks");
    let nm_dir = temp_root.join("node_modules/pkg");
    std::fs::create_dir_all(&hooks_dir).expect("create hooks dir");
    std::fs::create_dir_all(&nm_dir).expect("create node_modules dir");

    let hook_rel = PathBuf::from("src/hooks/useOrders.ts");
    let hook_src = r#"export interface OrderItem {
  id: string;
}

export type OrderStatus = "open" | "closed";

export function useOrders(status: OrderStatus): OrderItem[] {
  return [];
}
"#;
    std::fs::write(temp_root.join(&hook_rel), hook_src).expect("write useOrders.ts");

    let nm_rel = PathBuf::from("node_modules/pkg/index.tsx");
    std::fs::write(
        temp_root.join(&nm_rel),
        "export const ShouldIgnoreNodeModules = () => <div/>;\n",
    )
    .expect("write node_modules file");

    let open_rel = PathBuf::from("src/components/OrderCard.tsx");
    let open_src = r"export const OrderCard = () => <section>Card</section>;

export function OrderList() {
  return <div><OrderCard /></div>;
}
";

    let open_buffers = vec![(open_rel.clone(), open_src.to_owned())];
    let workspace_files = vec![open_rel.clone(), hook_rel.clone(), nm_rel];
    let skip_paths = HashSet::new();

    let entries = index_js_ts_project_symbols(
        &open_buffers,
        Some(&temp_root),
        &workspace_files,
        &skip_paths,
        None,
    );

    drop(std::fs::remove_dir_all(&temp_root));

    let mut engine = SearchEngine::new();

    // React component from open buffer appears in Symbols and All with exact file:line target.
    let card_hits = engine.search(&entries, SearchScope::Symbols, "OrderCard");
    assert!(!card_hits.is_empty(), "expected OrderCard in Symbols scope");
    assert_eq!(card_hits[0].entry.title, "OrderCard");
    assert!(card_hits[0].entry.subtitle.contains("Component"));
    assert_eq!(
        card_hits[0].entry.target,
        SearchTarget::Symbol {
            path: Some(open_rel),
            line: 1,
            col: 14,
        }
    );

    // Custom hook from disk file appears in Symbols and All with exact file:line target.
    let hook_hits = engine.search(&entries, SearchScope::Symbols, "useOrders");
    assert!(!hook_hits.is_empty(), "expected useOrders in Symbols scope");
    assert_eq!(hook_hits[0].entry.title, "useOrders");
    assert!(hook_hits[0].entry.subtitle.contains("Hook"));
    assert_eq!(
        hook_hits[0].entry.target,
        SearchTarget::Symbol {
            path: Some(hook_rel.clone()),
            line: 7,
            col: 17,
        }
    );

    // TypeScript interface and type alias are also searchable in All and Symbols.
    let iface_hits = engine.search(&entries, SearchScope::All, "OrderItem");
    assert!(
        iface_hits.iter().any(|h| {
            h.entry.title == "OrderItem"
                && h.entry.kind == SearchEntryKind::Symbol
                && h.entry.target
                    == SearchTarget::Symbol {
                        path: Some(hook_rel.clone()),
                        line: 1,
                        col: 18,
                    }
        }),
        "expected OrderItem interface in All scope"
    );

    let type_hits = engine.search(&entries, SearchScope::Symbols, "OrderStatus");
    assert!(
        type_hits.iter().any(|h| h.entry.title == "OrderStatus"),
        "expected OrderStatus type alias in Symbols scope"
    );

    // Async append_entries updates an already-open SearchEverywhereState live.
    let mut modal = SearchEverywhereState::new();
    modal.open_with_scope(Vec::new(), SearchScope::Symbols);
    assert_eq!(modal.hits(), []);
    modal.append_entries(entries);
    assert!(
        modal.hits().iter().any(|h| h.entry.title == "useOrders"),
        "append_entries should populate useOrders into open modal"
    );
    assert!(
        !modal
            .hits()
            .iter()
            .any(|h| h.entry.title == "ShouldIgnoreNodeModules"),
        "node_modules symbols must be excluded"
    );
}
