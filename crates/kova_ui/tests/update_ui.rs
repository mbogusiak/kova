//! Headless integration tests for `kova_ui` self-update UI (`KOVA-072`):
//! `UpdateModalModel`, top banner visibility/dismissal, Search Everywhere action indexing,
//! and Settings UI `Updates` category toggle.

#![allow(
    clippy::expect_used,
    reason = "integration test harness aborts on invalid test fixtures"
)]

use kova_core::builtin_actions::{builtin_action_registry_ref, ids};
use kova_ui::app_menu::{APP_MENU_NAME, app_menus};
use kova_ui::keymap::ShellAction;
use kova_ui::search::{
    SearchEngine, SearchEntry, SearchEntryKind, SearchEverywhereState, SearchKeyOutcome,
    SearchScope, SearchTarget,
};
use kova_ui::settings::model::{SettingValue, SettingsCategory, SettingsFormModel, descriptor};
use kova_ui::{
    UpdateFailureKind, UpdateKeyOutcome, UpdateModalButton, UpdateModalModel, UpdateUiState,
    format_bytes,
};

#[test]
fn update_modal_state_transitions_keyboard_and_installing_guard() {
    let mut modal = UpdateModalModel::new();
    assert_eq!(modal.state(), &UpdateUiState::Idle);
    assert!(!modal.is_modal_open());
    assert!(!modal.should_show_banner());
    assert_eq!(
        modal.buttons(),
        [UpdateModalButton::CheckAgain, UpdateModalButton::Close]
    );
    assert_eq!(modal.focused_button(), UpdateModalButton::CheckAgain);

    modal.open_modal();
    assert!(modal.is_modal_open());
    assert_eq!(modal.handle_key("tab", false), UpdateKeyOutcome::Consumed);
    assert_eq!(modal.focused_button(), UpdateModalButton::Close);
    assert_eq!(
        modal.handle_key("enter", false),
        UpdateKeyOutcome::Activate(UpdateModalButton::Close)
    );
    assert_eq!(modal.handle_key("escape", false), UpdateKeyOutcome::Close);

    // Checking -> Available.
    modal.apply_state(UpdateUiState::Checking);
    assert_eq!(
        modal.buttons(),
        [UpdateModalButton::Hide, UpdateModalButton::Cancel]
    );

    modal.apply_state(UpdateUiState::Available {
        current: "0.1.0".to_owned(),
        latest: "0.2.0".to_owned(),
        release_date: Some("2026-12-01T12:00:00Z".to_owned()),
        artifact_name: "kova-0.2.0-macos-arm64.zip".to_owned(),
        artifact_size: 44_040_192,
        sha256_prefix: "0123456789ab".to_owned(),
    });
    assert_eq!(modal.focused_button(), UpdateModalButton::UpdateNow);
    assert_eq!(
        modal.handle_key("enter", false),
        UpdateKeyOutcome::Activate(UpdateModalButton::UpdateNow)
    );

    // Downloading progress formatting.
    modal.apply_state(UpdateUiState::Downloading {
        version: "0.2.0".to_owned(),
        downloaded_bytes: 22_020_096,
        total_bytes: Some(44_040_192),
    });
    assert_eq!(modal.progress_percent(), Some(50));
    assert!(modal.banner_summary().expect("summary").contains("50%"));
    assert_eq!(format_bytes(512), "512 B");
    assert_eq!(format_bytes(2048), "2.0 KB");
    assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");

    // Installing disables Cancel (no mid-swap cancel) and skips it during Tab cycling.
    modal.apply_state(UpdateUiState::Installing {
        version: "0.2.0".to_owned(),
    });
    assert!(modal.is_button_enabled(UpdateModalButton::Hide));
    assert!(!modal.is_button_enabled(UpdateModalButton::Cancel));
    assert!(!modal.is_button_enabled(UpdateModalButton::UpdateNow));
    assert_eq!(modal.focused_button(), UpdateModalButton::Hide);
    assert_eq!(modal.handle_key("tab", false), UpdateKeyOutcome::Consumed);
    assert_eq!(modal.focused_button(), UpdateModalButton::Hide);

    // ReadyToRestart preserves dirty-editor warning flag.
    modal.set_has_unsaved_edits(true);
    assert!(modal.has_unsaved_edits());
    modal.apply_state(UpdateUiState::ReadyToRestart {
        version: "0.2.0".to_owned(),
    });
    assert_eq!(modal.focused_button(), UpdateModalButton::RestartToUpdate);
    assert_eq!(
        modal.handle_key("enter", false),
        UpdateKeyOutcome::Activate(UpdateModalButton::RestartToUpdate)
    );

    // UnsupportedPlatform only shows Close; Network shows Retry + Close.
    modal.apply_state(UpdateUiState::Failed {
        kind: UpdateFailureKind::UnsupportedPlatform,
        message: "unsupported".to_owned(),
        detail: None,
    });
    assert_eq!(modal.buttons(), [UpdateModalButton::Close]);
    modal.apply_state(UpdateUiState::Failed {
        kind: UpdateFailureKind::Network,
        message: "timeout".to_owned(),
        detail: None,
    });
    assert_eq!(
        modal.buttons(),
        [UpdateModalButton::CheckAgain, UpdateModalButton::Close]
    );
    assert_eq!(modal.buttons()[0].label_for(modal.state()), "Retry");
}

#[test]
fn update_banner_visibility_dismissal_and_hide_reopen_flow() {
    let mut modal = UpdateModalModel::new();
    let available = UpdateUiState::Available {
        current: "0.1.0".to_owned(),
        latest: "0.2.0".to_owned(),
        release_date: None,
        artifact_name: "kova-0.2.0-linux-x86_64.tar.gz".to_owned(),
        artifact_size: 10_000_000,
        sha256_prefix: "abcdef012345".to_owned(),
    };
    modal.apply_state(available.clone());
    assert!(modal.should_show_banner());
    assert_eq!(
        modal.banner_summary().as_deref(),
        Some("Kova v0.2.0 is available")
    );

    // Dismissing banner hides it even on duplicate Available broadcast for same version.
    modal.dismiss_banner();
    assert!(!modal.should_show_banner());
    modal.apply_state(available);
    assert!(!modal.should_show_banner());

    // Starting download and minimizing modal re-surfaces the compact progress banner.
    modal.open_modal();
    assert!(!modal.should_show_banner());
    modal.apply_state(UpdateUiState::Downloading {
        version: "0.2.0".to_owned(),
        downloaded_bytes: 1_000_000,
        total_bytes: Some(10_000_000),
    });
    modal.hide_modal();
    assert!(!modal.is_modal_open());
    assert!(modal.should_show_banner());
    assert!(!modal.is_banner_dismissed());

    // ReadyToRestart banner shows version and can be dismissed via Later.
    modal.apply_state(UpdateUiState::ReadyToRestart {
        version: "0.2.0".to_owned(),
    });
    assert!(modal.should_show_banner());
    assert_eq!(
        modal.banner_summary().as_deref(),
        Some("Kova v0.2.0 is ready")
    );
    modal.dismiss_banner();
    assert!(!modal.should_show_banner());
}

#[test]
fn menu_and_search_everywhere_expose_check_for_updates() {
    let menus = app_menus(&[]);
    assert_eq!(menus[0].name, APP_MENU_NAME);

    let spec = builtin_action_registry_ref()
        .iter()
        .find(|d| d.id.as_str() == ids::APP_CHECK_FOR_UPDATES)
        .expect("app.check_for_updates registered in BUILTIN_SPECS");
    assert_eq!(spec.title, "Check for Updates...");
    assert_eq!(
        ShellAction::from_action_id(&spec.id),
        Some(ShellAction::CheckForUpdates)
    );

    let entries: Vec<SearchEntry> = builtin_action_registry_ref()
        .iter()
        .filter_map(|desc| {
            let action = ShellAction::from_action_id(&desc.id)?;
            Some(SearchEntry {
                kind: SearchEntryKind::Action,
                title: desc.title.clone().into_owned(),
                subtitle: desc.id.as_str().to_owned(),
                match_text: format!("{} {}", desc.title, desc.id),
                icon: SearchEntryKind::Action.default_icon(),
                shortcut_hint: None,
                target: SearchTarget::Action(action),
            })
        })
        .collect();

    let mut engine = SearchEngine::new();
    let hits = engine.search(&entries, SearchScope::Actions, "check for updates");
    assert_ne!(hits.len(), 0);
    assert_eq!(hits[0].entry.title, "Check for Updates...");
    assert_eq!(
        hits[0].entry.target,
        SearchTarget::Action(ShellAction::CheckForUpdates)
    );

    let mut modal = SearchEverywhereState::new();
    modal.open(entries);
    for ch in ["u", "p", "d", "a", "t", "e", "s"] {
        let mut ks = gpui::Keystroke::parse(ch).expect("key");
        ks.key_char = Some(ch.to_owned());
        assert_eq!(modal.handle_key(&ks), SearchKeyOutcome::Consumed);
    }
    assert!(
        modal
            .hits()
            .iter()
            .any(|h| h.entry.target == SearchTarget::Action(ShellAction::CheckForUpdates))
    );
}

#[test]
fn settings_updates_category_toggles_auto_check_preserving_comments() {
    let desc = descriptor("updates.auto_check_updates").expect("descriptor");
    assert_eq!(desc.category, SettingsCategory::Updates);
    assert_eq!(SettingsCategory::Updates.toml_table(), "[updates]");

    let src = "# Keep comment\n[updates]\nauto_check_updates = true # inline\n";
    let mut model = SettingsFormModel::from_toml(src).expect("valid toml");
    assert_eq!(
        model.value("updates.auto_check_updates"),
        Some(SettingValue::Bool(true))
    );

    let out = model
        .toggle("updates.auto_check_updates")
        .expect("toggle updates");
    assert_eq!(
        model.value("updates.auto_check_updates"),
        Some(SettingValue::Bool(false))
    );
    assert!(out.contains("# Keep comment"));
    assert!(out.contains("auto_check_updates = false # inline"));
}
