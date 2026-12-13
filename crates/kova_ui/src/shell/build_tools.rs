//! Maven / Gradle `BuildTools` view hosted in the center editor area (`KOVA-087` / `KOVA-096`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use kova_core::{
    BuildCommandOptions, BuildToolCommand, BuildToolKind, BuildToolProject, build_tool_command,
    parse_build_tool_project,
};

use super::{Palette, WorkspaceShell};
use crate::dock::{BuildLogKind, DockLayoutState, DockToolId, FocusedRegion, TabGroupModel, TabId};

/// Virtual document path used to open or focus the `BuildTools` tab in the center editor host.
pub const BUILD_TOOLS_TAB_KEY: &str = "kova-build-tools://workspace";

/// Display title of the `BuildTools` tab inside the center editor host.
pub const BUILD_TOOLS_TAB_TITLE: &str = "Maven / Gradle";

/// Action title registered in *Find Action* and the top-bar *Build* menu.
pub const BUILD_TOOLS_ACTION_TITLE: &str = "Maven / Gradle BuildTools";

/// Entry point from which a user opens Maven / Gradle `BuildTools` (`KOVA-096`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuildToolsEntryPoint {
    /// Selected from the project top-bar *Build* dropdown menu.
    TopBarBuildMenu,
    /// Selected from *Find Action* (`Cmd+Shift+A` / `Ctrl+Shift+A`).
    FindAction,
}

/// One flattened row rendered in the Maven / Gradle `BuildTools` task tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildToolRow {
    /// Indented display label.
    pub label: String,
    /// Runnable goal/task or `profile:<name>` target identifier, if interactive.
    pub target: Option<String>,
    /// Whether clicking this row selects a runnable target or toggles a profile.
    pub runnable: bool,
}

/// Opens or focuses the single virtual `BuildTools` tab in `tabs` without altering left/right docks.
///
/// Both [`BuildToolsEntryPoint::TopBarBuildMenu`] and [`BuildToolsEntryPoint::FindAction`] route
/// through this helper so the center editor host remains the single destination for `BuildTools`.
pub fn open_build_tools_in_center_tabs(
    tabs: &mut TabGroupModel,
    dock_layout: &mut DockLayoutState,
    _entry_point: BuildToolsEntryPoint,
) -> TabId {
    let tab_id = tabs.open_or_focus(
        Some(Path::new(BUILD_TOOLS_TAB_KEY)),
        BUILD_TOOLS_TAB_TITLE,
        "BuildTools",
    );
    dock_layout.focus(FocusedRegion::EditorPane(tabs.pane_id()));
    tab_id
}

/// Build-system-specific glyph shown for the Build Tools icon.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BuildToolStripeIcon {
    /// Maven's lowercase `m` mark.
    Maven,
    /// Gradle's elephant mark.
    Gradle,
    /// Node.js / `package.json` scripts mark.
    Node,
    /// Generic symbol while no build project is detected.
    Generic,
}

#[cfg(test)]
pub(super) const fn stripe_icon_for(tool: Option<BuildToolKind>) -> BuildToolStripeIcon {
    match tool {
        Some(BuildToolKind::Maven) => BuildToolStripeIcon::Maven,
        Some(BuildToolKind::Gradle) => BuildToolStripeIcon::Gradle,
        Some(BuildToolKind::Node) => BuildToolStripeIcon::Node,
        None => BuildToolStripeIcon::Generic,
    }
}

/// Headless state of the Maven / Gradle `BuildTools` view (`KOVA-087` / `KOVA-096`).
#[derive(Debug, Clone, Default)]
pub struct BuildToolsState {
    root: Option<PathBuf>,
    project: Option<BuildToolProject>,
    selected: Option<String>,
    enabled_profiles: Vec<String>,
    offline: bool,
    skip_tests: bool,
    expanded: bool,
}

impl BuildToolsState {
    /// Reloads the Maven / Gradle project model for `root`.
    pub fn reload(&mut self, root: Option<PathBuf>) {
        self.project = root.as_deref().and_then(parse_build_tool_project);
        self.root = root;
        self.selected = None;
        self.enabled_profiles.clear();
        self.expanded = self.project.is_some();
    }

    /// Returns the parsed Maven / Gradle project model, if one was detected.
    #[must_use]
    pub const fn project(&self) -> Option<&BuildToolProject> {
        self.project.as_ref()
    }

    /// Returns the root path this state was last loaded for.
    #[must_use]
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Returns the currently selected goal/task target, if any.
    #[must_use]
    pub fn selected_target(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// Selects a runnable goal/task target.
    pub fn select_target(&mut self, target: impl Into<String>) {
        self.selected = Some(target.into());
    }

    /// Toggles a Maven profile by name and returns whether it is now enabled.
    pub fn toggle_profile(&mut self, profile: &str) -> bool {
        if let Some(index) = self.enabled_profiles.iter().position(|p| p == profile) {
            self.enabled_profiles.remove(index);
            false
        } else {
            self.enabled_profiles.push(profile.to_owned());
            true
        }
    }

    /// Returns the currently enabled Maven profiles.
    #[must_use]
    pub fn enabled_profiles(&self) -> &[String] {
        &self.enabled_profiles
    }

    /// Toggles offline build mode (`-o` / `--offline`) and returns the new value.
    pub const fn toggle_offline(&mut self) -> bool {
        self.offline = !self.offline;
        self.offline
    }

    /// Whether offline mode is currently enabled.
    #[must_use]
    pub const fn is_offline(&self) -> bool {
        self.offline
    }

    /// Toggles skip-tests mode (`-DskipTests` / `-x test`) and returns the new value.
    pub const fn toggle_skip_tests(&mut self) -> bool {
        self.skip_tests = !self.skip_tests;
        self.skip_tests
    }

    /// Whether skip-tests mode is currently enabled.
    #[must_use]
    pub const fn is_skip_tests(&self) -> bool {
        self.skip_tests
    }

    /// Expands or collapses the `BuildTools` tree.
    pub const fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
    }

    /// Whether the `BuildTools` tree is currently expanded.
    #[must_use]
    pub const fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// Returns the flattened tree rows for the currently loaded project.
    #[must_use]
    pub fn flattened_rows(&self) -> Vec<BuildToolRow> {
        let Some(project) = self.project.as_ref() else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        if self.expanded {
            flatten_build_tree(
                &project.sections,
                0,
                "",
                None,
                &self.enabled_profiles,
                &mut rows,
            );
        } else {
            for section in &project.sections {
                rows.push(BuildToolRow {
                    label: section.name.clone(),
                    target: None,
                    runnable: false,
                });
                if section.name == "Modules" {
                    rows.extend(section.children.iter().map(|module| BuildToolRow {
                        label: format!("  {}", module.name),
                        target: None,
                        runnable: false,
                    }));
                }
            }
        }
        rows
    }

    /// Builds the CLI command for the currently selected goal/task (or download-sources action).
    #[must_use]
    pub fn build_selected_command(&self, download_sources: bool) -> Option<BuildToolCommand> {
        let root = self.root.as_deref()?;
        let project = self.project.as_ref()?;
        if download_sources && project.tool != BuildToolKind::Maven {
            return None;
        }
        let target = if download_sources {
            ""
        } else {
            self.selected.as_deref()?
        };
        Some(build_tool_command(
            root,
            project.tool,
            target,
            &self.options(download_sources),
        ))
    }

    fn options(&self, download_sources: bool) -> BuildCommandOptions {
        BuildCommandOptions {
            offline: self.offline,
            skip_tests: self.skip_tests,
            profiles: self.enabled_profiles.clone(),
            download_sources,
        }
    }
}

impl WorkspaceShell {
    /// Renders the Maven / Gradle `BuildTools` view inside a center editor host tab (`KOVA-096`).
    #[allow(
        clippy::too_many_lines,
        reason = "The BuildTools center view keeps its header, tree rows, and click interactions together."
    )]
    pub(crate) fn render_build_tools_view(&self, p: Palette, cx: &Context<'_, Self>) -> AnyElement {
        let state = &self.build_tools;
        let root = self.project.root_owned();
        let project = state.project.as_ref().filter(|_| state.root == root);
        let title = project.map_or(BUILD_TOOLS_TAB_TITLE, |m| match m.tool {
            BuildToolKind::Maven => "Maven BuildTools",
            BuildToolKind::Gradle => "Gradle BuildTools",
            BuildToolKind::Node => "Node / Package Scripts",
        });
        let header = div()
            .h(px(34.0))
            .flex_none()
            .px(px(12.0))
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(p.border_subtle)
            .bg(p.island)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(p.text_primary)
                    .child(title),
            )
            .child(self.build_tools_toolbar(p, cx));
        let body = if project.is_some() {
            let rows = state.flattened_rows();
            div()
                .id("build-tools-tree")
                .flex_1()
                .w_full()
                .overflow_y_scroll()
                .py(px(4.0))
                .children(rows.into_iter().enumerate().map(|(index, entry)| {
                    let selected = entry.target.as_deref() == state.selected.as_deref()
                        && entry.target.is_some();
                    let mut row = div()
                        .id(("build-tools-row", index))
                        .h(px(24.0))
                        .px(px(12.0))
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(if selected {
                            p.text_primary
                        } else {
                            p.text_secondary
                        })
                        .bg(if selected { p.active } else { p.island })
                        .child(entry.label);
                    if entry.runnable {
                        let target = entry.target;
                        row = row.cursor_pointer().hover(move |s| s.bg(p.hover)).on_click(
                            cx.listener(move |this, _: &ClickEvent, _, cx| {
                                if let Some(profile) =
                                    target.as_deref().and_then(|t| t.strip_prefix("profile:"))
                                {
                                    this.build_tools.toggle_profile(profile);
                                } else {
                                    this.build_tools.selected.clone_from(&target);
                                }
                                cx.notify();
                            }),
                        );
                    }
                    row
                }))
        } else {
            div()
                .id("build-tools-empty")
                .flex_1()
                .p(px(16.0))
                .text_size(px(11.0))
                .text_color(p.text_muted)
                .child("Open a project containing pom.xml, build.gradle(.kts), or package.json")
        };

        div()
            .id("center-host-build-tools")
            .flex_1()
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .bg(p.island)
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn build_tools_toolbar(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let button = |label: &'static str| {
            div()
                .id(label)
                .px(px(4.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .rounded(px(3.0))
                .cursor_pointer()
                .text_color(p.text_secondary)
                .text_size(px(12.0))
                .hover(move |style| style.bg(p.hover))
                .child(label)
        };
        div()
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(
                button("↻").on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.build_tools.reload(this.project.root_owned());
                    cx.notify();
                })),
            )
            .child(
                button("↓").on_click(
                    cx.listener(|this, _: &ClickEvent, _, cx| this.run_build_tool(true, cx)),
                ),
            )
            .child(
                button("⊞").on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.build_tools.expanded = !this.build_tools.expanded;
                    cx.notify();
                })),
            )
            .child(button("▶").on_click(
                cx.listener(|this, _: &ClickEvent, _, cx| this.run_build_tool(false, cx)),
            ))
            .child(
                button(if self.build_tools.offline {
                    "◉"
                } else {
                    "○"
                })
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.build_tools.toggle_offline();
                    cx.notify();
                })),
            )
            .child(
                button(if self.build_tools.skip_tests {
                    "⊘"
                } else {
                    "T"
                })
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.build_tools.toggle_skip_tests();
                    cx.notify();
                })),
            )
    }

    fn run_build_tool(&mut self, download_sources: bool, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root_owned() else {
            return;
        };
        let Some(project) = self.build_tools.project.as_ref() else {
            return;
        };
        let tool = project.tool;
        if download_sources && tool != BuildToolKind::Maven {
            let tool_name = match tool {
                BuildToolKind::Gradle => "Gradle",
                BuildToolKind::Node => "Node.js",
                BuildToolKind::Maven => "Maven",
            };
            self.bottom_panel.append_build_log(
                format!("Download Sources is not supported for {tool_name} projects"),
                BuildLogKind::Stderr,
                None,
            );
            self.dock_layout.bottom_open = Some(DockToolId::Run);
            cx.notify();
            return;
        }
        let target = if download_sources {
            String::new()
        } else if let Some(target) = self.build_tools.selected.clone() {
            target
        } else {
            return;
        };
        if tool == BuildToolKind::Node && kova_core::is_dev_server_script(&target) {
            self.run_node_script_as_project_run(&target, BTreeMap::new(), cx);
            return;
        }
        let command = build_tool_command(
            &root,
            tool,
            &target,
            &self.build_tools.options(download_sources),
        );
        self.next_build_run_id = self.next_build_run_id.saturating_add(1);
        let run_id = self.next_build_run_id;
        let label = match tool {
            BuildToolKind::Maven => format!("Maven {target}"),
            BuildToolKind::Gradle => format!("Gradle {target}"),
            BuildToolKind::Node => format!("{} {target}", command.program.display()),
        };
        self.active_build_run_id = Some(run_id);
        self.bottom_panel.clear_build_problems();
        self.bottom_panel.start_build(label.clone());
        self.dock_layout.bottom_open = Some(DockToolId::Run);
        self.run_panel_shows_project = false;
        let pending_saves = self.save_dirty_project_files(cx);
        let request = super::BuildRunRequest {
            worktree_id: self.active_worktree_id(),
            run_id,
            label,
            project_root: Some(root),
            env: BTreeMap::new(),
            command: Some(command),
            pending_saves,
        };
        if let Some(sink) = &self.build_sink {
            sink(request);
        } else {
            self.bottom_panel.append_build_log(
                "No build runner attached",
                BuildLogKind::Stderr,
                None,
            );
            self.bottom_panel.finish_build(false, 0);
            self.active_build_run_id = None;
        }
        cx.notify();
    }
}

fn flatten_build_tree(
    nodes: &[kova_core::BuildTreeNode],
    depth: usize,
    parent: &str,
    active_module: Option<&str>,
    enabled_profiles: &[String],
    rows: &mut Vec<BuildToolRow>,
) {
    for node in nodes {
        let is_profile = parent == "Profiles";
        let module = if parent == "Modules" {
            let module_path = node.detail.as_deref().unwrap_or(&node.name);
            Some(active_module.map_or_else(
                || module_path.to_owned(),
                |parent_path| format!("{parent_path}/{module_path}"),
            ))
        } else {
            active_module.map(str::to_owned)
        };
        let prefix = "  ".repeat(depth + 1);
        let label = if is_profile {
            let checked = enabled_profiles.contains(&node.name);
            format!("{prefix}{} {}", if checked { "☑" } else { "□" }, node.name)
        } else {
            let detail = if parent == "Modules" {
                String::new()
            } else {
                node.detail
                    .as_ref()
                    .map_or_else(String::new, |detail| format!(" ({detail})"))
            };
            format!("{prefix}{}{detail}", node.name)
        };
        let target = if is_profile {
            Some(format!("profile:{}", node.name))
        } else if node.runnable {
            Some(if let Some(module) = module.as_deref() {
                format!("module:{module}::{}", node.name)
            } else {
                node.name.clone()
            })
        } else {
            None
        };
        rows.push(BuildToolRow {
            label,
            target,
            runnable: node.runnable || is_profile,
        });
        flatten_build_tree(
            &node.children,
            depth + 1,
            &node.name,
            module.as_deref(),
            enabled_profiles,
            rows,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{BuildToolStripeIcon, flatten_build_tree, stripe_icon_for};
    use kova_core::{BuildToolKind, BuildTreeNode};

    #[test]
    fn stripe_icon_tracks_detected_build_tool() {
        assert_eq!(
            stripe_icon_for(Some(BuildToolKind::Maven)),
            BuildToolStripeIcon::Maven
        );
        assert_eq!(
            stripe_icon_for(Some(BuildToolKind::Gradle)),
            BuildToolStripeIcon::Gradle
        );
        assert_eq!(
            stripe_icon_for(Some(BuildToolKind::Node)),
            BuildToolStripeIcon::Node
        );
        assert_eq!(stripe_icon_for(None), BuildToolStripeIcon::Generic);
    }

    #[test]
    fn build_tools_state_loads_react_package_json_scripts_in_priority_order() {
        let root =
            std::env::temp_dir().join(format!("kova-ui-react-build-tools-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("create temp react project");
        std::fs::write(
            root.join("package.json"),
            r#"{
                "name": "web-client",
                "scripts": {
                    "lint": "eslint .",
                    "test": "vitest",
                    "build": "vite build",
                    "dev": "vite"
                },
                "dependencies": { "react": "^19.0.0" }
            }"#,
        )
        .expect("write package.json");
        std::fs::write(root.join("pnpm-lock.yaml"), "").expect("write pnpm lock");

        let mut state = super::BuildToolsState::default();
        state.reload(Some(root.clone()));
        let project = state.project().expect("loaded Node build project");
        assert_eq!(project.tool, BuildToolKind::Node);

        let runnable_targets: Vec<String> = state
            .flattened_rows()
            .into_iter()
            .filter(|row| row.runnable)
            .filter_map(|row| row.target)
            .collect();
        assert_eq!(runnable_targets, ["dev", "build", "test", "lint"]);

        state.select_target("dev");
        let cmd = state
            .build_selected_command(false)
            .expect("pnpm run dev command");
        assert_eq!(cmd.program, std::path::Path::new("pnpm"));
        assert_eq!(cmd.args, ["run", "dev"]);
        assert_eq!(state.build_selected_command(true), None);
        std::fs::remove_dir_all(&root).expect("cleanup temp react project");
    }

    #[test]
    fn flattened_module_goals_keep_their_module_context() {
        let project_tree = [BuildTreeNode {
            name: "Modules".to_owned(),
            detail: None,
            runnable: false,
            children: vec![BuildTreeNode {
                name: "app".to_owned(),
                detail: Some("modules/app".to_owned()),
                runnable: false,
                children: vec![BuildTreeNode {
                    name: "Plugins".to_owned(),
                    detail: None,
                    runnable: false,
                    children: vec![BuildTreeNode {
                        name: "compiler:compile".to_owned(),
                        detail: None,
                        runnable: true,
                        children: Vec::new(),
                    }],
                }],
            }],
        }];
        let mut rows = Vec::new();

        flatten_build_tree(&project_tree, 0, "", None, &[], &mut rows);

        assert!(rows.iter().any(|row| {
            row.label.contains("compiler:compile")
                && row.target.as_deref() == Some("module:modules/app::compiler:compile")
                && row.runnable
        }));
    }
}
