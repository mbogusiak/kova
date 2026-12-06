//! UI routing and task-usability tests for Maven / Gradle `BuildTools` (`KOVA-096`).
//!
//! Verifies that `BuildTools` is reachable from both the project top-bar *Build* menu
//! and *Find Action*, opens inside the center editor host without adding a dock column
//! or left-panel mode, and keeps `KOVA-087` Maven/Gradle tasks usable.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests assert explicit routing and task invariants"
)]

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::MenuItem;
use kova_core::BuildToolKind;
use kova_ui::app_menu::app_menus;
use kova_ui::dock::{
    DockLayoutState, DockToolId, FocusedRegion, LeftPanelMode, PaneId, TabGroupModel,
};
use kova_ui::keymap::ShellAction;
use kova_ui::search::{
    SearchEntry, SearchEntryKind, SearchEverywhereState, SearchScope, SearchTarget,
};
use kova_ui::{
    BUILD_TOOLS_ACTION_TITLE, BUILD_TOOLS_TAB_KEY, BUILD_TOOLS_TAB_TITLE, BuildToolsEntryPoint,
    BuildToolsState, open_build_tools_in_center_tabs,
};

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("kova-096-{prefix}-{nanos}"));
    fs::create_dir_all(&dir).expect("create temp project dir");
    dir
}

#[test]
fn build_tools_is_reachable_from_top_bar_build_menu_and_find_action_in_center_host() {
    // 1. Verify native/top-bar Build menu exposes Maven / Gradle BuildTools.
    let menus = app_menus(&[]);
    let build_menu = menus
        .iter()
        .find(|m| m.name.as_ref() == "Build")
        .expect("Build menu exists");
    let build_items: Vec<String> = build_menu
        .items
        .iter()
        .filter_map(|item| match item {
            MenuItem::Action { name, .. } => Some(name.to_string()),
            _ => None,
        })
        .collect();
    assert!(
        build_items
            .iter()
            .any(|name| name == BUILD_TOOLS_ACTION_TITLE)
    );

    // 2. Verify Find Action discovers ShellAction::OpenBuildTools.
    let mut search = SearchEverywhereState::new();
    search.open_with_scope(
        vec![
            SearchEntry {
                kind: SearchEntryKind::Action,
                title: "Build Project".to_owned(),
                subtitle: "build.build_project".to_owned(),
                match_text: "Build Project build.build_project".to_owned(),
                icon: SearchEntryKind::Action.default_icon(),
                shortcut_hint: None,
                target: SearchTarget::Action(ShellAction::BuildProject),
            },
            SearchEntry {
                kind: SearchEntryKind::Action,
                title: BUILD_TOOLS_ACTION_TITLE.to_owned(),
                subtitle: "build.build_tools".to_owned(),
                match_text: format!("{BUILD_TOOLS_ACTION_TITLE} maven gradle build tools"),
                icon: SearchEntryKind::Action.default_icon(),
                shortcut_hint: None,
                target: SearchTarget::Action(ShellAction::OpenBuildTools),
            },
        ],
        SearchScope::Actions,
    );
    for ch in "BuildTools".chars() {
        let mut ks = gpui::Keystroke::parse(&ch.to_ascii_lowercase().to_string()).expect("key");
        ks.key_char = Some(ch.to_string());
        let _ = search.handle_key(&ks);
    }
    let hit = search
        .hits()
        .get(search.selected())
        .expect("Find Action should match Maven / Gradle BuildTools");
    assert_eq!(
        hit.entry.target,
        SearchTarget::Action(ShellAction::OpenBuildTools)
    );

    // 3. Opening from TopBarBuildMenu routes to center TabGroupModel without touching docks.
    let mut layout = DockLayoutState::default();
    layout.toggle_left_mode(LeftPanelMode::Git, PaneId(1));
    let mut center_tabs = TabGroupModel::new(PaneId(1));
    center_tabs.open_or_focus(
        Some(std::path::Path::new("/work/src/Main.java")),
        "Main.java",
        "Java",
    );

    let tab_from_menu = open_build_tools_in_center_tabs(
        &mut center_tabs,
        &mut layout,
        BuildToolsEntryPoint::TopBarBuildMenu,
    );
    assert_eq!(layout.left_open, Some(DockToolId::Commit));
    assert_eq!(layout.right_open, None);
    assert_eq!(layout.focused, FocusedRegion::EditorPane(PaneId(1)));
    assert_eq!(center_tabs.active_tab_id(), Some(tab_from_menu));
    let active_tab = center_tabs.active_tab().expect("active BuildTools tab");
    assert_eq!(active_tab.title, BUILD_TOOLS_TAB_TITLE);
    assert_eq!(
        active_tab.path.as_deref(),
        Some(std::path::Path::new(BUILD_TOOLS_TAB_KEY))
    );

    // 4. Opening again via FindAction focuses the same center tab without duplicating it
    //    or adding any dock column or left-panel mode.
    let tab_from_find_action = open_build_tools_in_center_tabs(
        &mut center_tabs,
        &mut layout,
        BuildToolsEntryPoint::FindAction,
    );
    assert_eq!(tab_from_find_action, tab_from_menu);
    assert_eq!(center_tabs.tabs().len(), 2);
    assert_eq!(layout.left_open, Some(DockToolId::Commit));
    assert_eq!(layout.right_open, None);

    // 5. Direct DockLayoutState::toggle_tool(BuildTools) never opens a right dock column.
    layout.toggle_tool(DockToolId::BuildTools, PaneId(1));
    assert_eq!(layout.right_open, None);
    assert_eq!(layout.left_open, Some(DockToolId::Commit));
}

#[test]
fn maven_build_tools_tasks_and_options_remain_usable() {
    let dir = unique_temp_dir("maven");
    fs::write(
        dir.join("pom.xml"),
        r"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>dev.kova</groupId>
  <artifactId>demo-maven</artifactId>
  <version>1.0.0</version>
  <profiles>
    <profile><id>dev</id></profile>
  </profiles>
</project>
",
    )
    .expect("write pom.xml");

    let mut state = BuildToolsState::default();
    state.reload(Some(dir.clone()));

    let project = state.project().expect("parsed Maven project");
    assert_eq!(project.tool, BuildToolKind::Maven);
    assert!(state.is_expanded());

    let rows = state.flattened_rows();
    assert!(
        rows.iter()
            .any(|row| row.target.as_deref() == Some("test") && row.runnable),
        "Maven lifecycle goal `test` must be runnable"
    );
    assert!(
        rows.iter()
            .any(|row| row.target.as_deref() == Some("profile:dev") && row.runnable),
        "Maven profile `dev` must be toggleable"
    );

    state.select_target("package");
    assert!(state.toggle_profile("dev"));
    assert!(state.toggle_offline());
    assert!(state.toggle_skip_tests());

    let cmd = state
        .build_selected_command(false)
        .expect("Maven command for selected goal");
    assert!(cmd.args.iter().any(|arg| arg == "package"));
    assert!(cmd.args.iter().any(|arg| arg == "-o"));
    assert!(cmd.args.iter().any(|arg| arg == "-DskipTests"));
    assert!(cmd.args.iter().any(|arg| arg == "-Pdev"));

    drop(fs::remove_dir_all(&dir));
}

#[test]
fn gradle_build_tools_tasks_and_options_remain_usable() {
    let dir = unique_temp_dir("gradle");
    fs::write(
        dir.join("build.gradle.kts"),
        r#"plugins {
    java
}
tasks.register("customCheck") {
    doLast { println("ok") }
}
"#,
    )
    .expect("write build.gradle.kts");

    let mut state = BuildToolsState::default();
    state.reload(Some(dir.clone()));

    let project = state.project().expect("parsed Gradle project");
    assert_eq!(project.tool, BuildToolKind::Gradle);

    let rows = state.flattened_rows();
    assert!(
        rows.iter()
            .any(|row| row.target.as_deref() == Some("build") && row.runnable),
        "Gradle task `build` must be runnable"
    );

    state.select_target("build");
    assert!(state.toggle_offline());
    assert!(state.toggle_skip_tests());

    let cmd = state
        .build_selected_command(false)
        .expect("Gradle command for selected task");
    assert!(cmd.args.iter().any(|arg| arg == "build"));
    assert!(cmd.args.iter().any(|arg| arg == "--offline"));
    assert!(cmd.args.iter().any(|arg| arg == "-x") && cmd.args.iter().any(|arg| arg == "test"));
    // Download Sources is unsupported for Gradle and returns None cleanly.
    assert_eq!(state.build_selected_command(true), None);

    drop(fs::remove_dir_all(&dir));
}
