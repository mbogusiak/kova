//! `IntelliJ`-style Maven / Gradle `BuildTools` tree view (`KOVA-087` / `KOVA-096`).
//!
//! Renders an interactive per-node expandable tree matching `IntelliJ` IDEA's Maven & Gradle
//! tool windows (Profiles, project root with `m`/`G` glyph, Lifecycle / Tasks, Plugins,
//! Dependencies, Repositories), supporting double-click goal/task execution, offline mode,
//! skip-tests mode, Maven profile toggles, and download sources.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, PathBuilder, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use kova_core::{
    BuildCommandOptions, BuildToolCommand, BuildToolKind, BuildToolProject, BuildTreeNode,
    build_tool_command, gradle_debug_command, merge_gradle_live_tasks, parse_build_tool_project,
    parse_gradle_tasks_output, resolve_build_tool_root,
};

use super::{Palette, WorkspaceShell, rgb_hex};
use crate::dock::project_icons::{
    paint_folder_outline, paint_outlined_rounded_rect, paint_rounded_rect, pt, stroke_segments,
    vector_icon,
};
use crate::dock::{BuildLogKind, DockLayoutState, DockToolId, FocusedRegion, TabGroupModel, TabId};

/// Virtual document path used to open or focus the `BuildTools` tab in the center editor host.
pub const BUILD_TOOLS_TAB_KEY: &str = "kova-build-tools://workspace";

/// Display title of the `BuildTools` tab inside the center editor host.
pub const BUILD_TOOLS_TAB_TITLE: &str = "Maven / Gradle";

/// Action title registered in *Find Action* and the top-bar *Build* menu.
pub const BUILD_TOOLS_ACTION_TITLE: &str = "Maven / Gradle BuildTools";

const MAVEN_BLUE: u32 = 0x35_74_F0;
const GRADLE_TEAL: u32 = 0x14_B8_A6;
const FOLDER_BADGE_BLUE: u32 = 0x3B_82_F6;
const RUN_GREEN: u32 = 0x3F_B9_50;
const TOGGLE_ACTIVE_BG: u32 = 0x2C_32_42;

/// Entry point from which a user opens Maven / Gradle `BuildTools` (`KOVA-096`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuildToolsEntryPoint {
    /// Selected from the project top-bar *Build* dropdown menu.
    TopBarBuildMenu,
    /// Selected from *Find Action* (`Cmd+Shift+A` / `Ctrl+Shift+A`).
    FindAction,
}

/// Visual icon category of a row in the Maven / Gradle tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildRowKind {
    /// Project or submodule root (`m` for Maven, `G` for Gradle).
    ProjectRoot(BuildToolKind),
    /// Collapsible folder section (`Profiles`, `Lifecycle`, `Plugins`, `Tasks`, etc.).
    SectionFolder {
        /// Whether to paint `IntelliJ`'s blue corner badge on the folder icon.
        badged: bool,
    },
    /// Runnable Maven goal, Gradle task, or Node script (`⚙` gear icon).
    Goal,
    /// Toggleable Maven profile row (`☑` / `☐`).
    Profile {
        /// Whether this profile is currently enabled (`-P<name>`).
        checked: bool,
    },
    /// Read-only dependency or repository leaf.
    Metadata,
}

/// One flattened row rendered in the Maven / Gradle `BuildTools` task tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildToolRow {
    /// Unique stable path identifier for per-node expand/collapse state.
    pub path_id: String,
    /// Visual nesting depth (`0` = top-level).
    pub depth: usize,
    /// Indented display label (also preserves legacy text representation for tests).
    pub label: String,
    /// Clean display text without leading spaces.
    pub name: String,
    /// Optional muted secondary metadata (version, scope, URL, script command).
    pub detail: Option<String>,
    /// Visual icon kind for this row.
    pub kind: BuildRowKind,
    /// Whether this node has child rows that can be expanded or collapsed.
    pub has_children: bool,
    /// Whether this node is currently expanded.
    pub is_expanded: bool,
    /// Runnable goal/task or `profile:<name>` target identifier, if interactive.
    pub target: Option<String>,
    /// Whether activating this row selects/runs a target or toggles a profile.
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
    /// Gradle's `G` mark.
    Gradle,
    /// Node.js / `package.json` scripts mark.
    Node,
    /// Generic symbol while no build project is detected.
    Generic,
}

/// Maps a detected [`BuildToolKind`] to its Tool Stripe icon flavor.
#[cfg(test)]
#[must_use]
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
    /// Actual directory containing `build.gradle(.kts)` / `pom.xml` (may be a monorepo
    /// sub-module such as `backend/`).
    effective_root: Option<PathBuf>,
    project: Option<BuildToolProject>,
    selected: Option<String>,
    enabled_profiles: Vec<String>,
    offline: bool,
    skip_tests: bool,
    expanded: bool,
    expanded_nodes: BTreeSet<String>,
}

impl BuildToolsState {
    /// Reloads the Maven / Gradle project model for `root` (including monorepo JVM sub-modules
    /// such as `backend/build.gradle.kts` when the repository root has no JVM manifest).
    pub fn reload(&mut self, root: Option<PathBuf>) {
        let resolved = root.as_deref().and_then(resolve_build_tool_root);
        self.effective_root = resolved.as_ref().map(|(dir, _)| dir.clone());
        self.project = self
            .effective_root
            .as_deref()
            .and_then(parse_build_tool_project);
        self.root = root;
        self.selected = None;
        self.enabled_profiles.clear();
        self.expanded = self.project.is_some();
        self.expanded_nodes.clear();
        if let Some(project) = self.project.as_ref() {
            seed_default_expanded(project, &mut self.expanded_nodes);
        }
    }

    /// Returns the actual directory containing the Maven/Gradle build file (e.g. `backend/`
    /// in a full-stack monorepo), falling back to [`Self::root`].
    #[must_use]
    pub fn execution_root(&self) -> Option<PathBuf> {
        self.effective_root.clone().or_else(|| self.root.clone())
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

    /// Merges live-discovered Gradle task groups into the loaded project when `root` still matches
    /// (`KOVA-151`, `KOVA-154`).
    pub fn merge_live_gradle_tasks(&mut self, root: &Path, discovered: Vec<BuildTreeNode>) {
        if self.root.as_deref() != Some(root) && self.effective_root.as_deref() != Some(root) {
            return;
        }
        if let Some(project) = self.project.as_mut() {
            merge_gradle_live_tasks(project, discovered);
        }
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

    /// Expands or collapses the entire `BuildTools` tree.
    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
        self.expanded_nodes.clear();
        if expanded && let Some(project) = self.project.as_ref() {
            collect_all_branch_paths(project, &mut self.expanded_nodes);
        }
    }

    /// Expands every collapsible node in the tree.
    pub fn expand_all(&mut self) {
        self.set_expanded(true);
    }

    /// Collapses every collapsible node in the tree.
    pub fn collapse_all(&mut self) {
        self.set_expanded(false);
    }

    /// Toggles expansion for a single tree node by its `path_id`.
    pub fn toggle_node(&mut self, path_id: &str) -> bool {
        if self.expanded_nodes.remove(path_id) {
            self.expanded = !self.expanded_nodes.is_empty();
            false
        } else {
            self.expanded_nodes.insert(path_id.to_owned());
            self.expanded = true;
            true
        }
    }

    /// Whether the `BuildTools` tree currently has any expanded nodes.
    #[must_use]
    pub const fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// Returns the visible tree rows honoring per-node expand/collapse state.
    ///
    /// Matches `IntelliJ` IDEA's visual hierarchy:
    /// - Maven: `Profiles` at top level, then `m <project-name>` containing `Lifecycle`,
    ///   `Plugins`, `Dependencies`, `Repositories` (and `Modules` if multi-module).
    /// - Gradle: `G <project-name>` containing `Tasks` (`build`, `verification`, `application`,
    ///   `help`, `other`), `Plugins`, `Dependencies`, `Repositories` (and `Modules`).
    #[must_use]
    pub fn visible_rows(&self) -> Vec<BuildToolRow> {
        let Some(project) = self.project.as_ref() else {
            return Vec::new();
        };
        let mut rows = Vec::new();

        // In IntelliJ Maven, `Profiles` sits at the very top above the `m <project>` node.
        if project.tool == BuildToolKind::Maven
            && let Some(profiles_section) = project.sections.iter().find(|s| s.name == "Profiles")
        {
            push_node_rows(
                profiles_section,
                0,
                "",
                "Profiles",
                None,
                project.tool,
                &self.enabled_profiles,
                &self.expanded_nodes,
                &mut rows,
            );
        }

        let root_path = format!("project:{}", project.name);
        let root_expanded = self.expanded_nodes.contains(&root_path);
        let project_sections: Vec<&BuildTreeNode> = project
            .sections
            .iter()
            .filter(|s| !(project.tool == BuildToolKind::Maven && s.name == "Profiles"))
            .collect();

        rows.push(BuildToolRow {
            path_id: root_path.clone(),
            depth: 0,
            label: project.name.clone(),
            name: project.name.clone(),
            detail: None,
            kind: BuildRowKind::ProjectRoot(project.tool),
            has_children: !project_sections.is_empty(),
            is_expanded: root_expanded,
            target: None,
            runnable: false,
        });

        if root_expanded {
            for section in project_sections {
                let path = format!("{root_path}/{}", section.name);
                push_node_rows(
                    section,
                    1,
                    "",
                    &path,
                    None,
                    project.tool,
                    &self.enabled_profiles,
                    &self.expanded_nodes,
                    &mut rows,
                );
            }
        }

        rows
    }

    /// Returns the flattened tree rows for the currently loaded project (legacy headless helper).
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
                    path_id: section.name.clone(),
                    depth: 0,
                    label: section.name.clone(),
                    name: section.name.clone(),
                    detail: None,
                    kind: BuildRowKind::SectionFolder { badged: true },
                    has_children: !section.children.is_empty(),
                    is_expanded: false,
                    target: None,
                    runnable: false,
                });
                if section.name == "Modules" {
                    rows.extend(section.children.iter().map(|module| BuildToolRow {
                        path_id: format!("Modules/{}", module.name),
                        depth: 1,
                        label: format!("  {}", module.name),
                        name: module.name.clone(),
                        detail: module.detail.clone(),
                        kind: BuildRowKind::ProjectRoot(project.tool),
                        has_children: !module.children.is_empty(),
                        is_expanded: false,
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

fn seed_default_expanded(project: &BuildToolProject, expanded: &mut BTreeSet<String>) {
    let root_path = format!("project:{}", project.name);
    expanded.insert(root_path.clone());
    match project.tool {
        BuildToolKind::Maven => {
            expanded.insert(format!("{root_path}/Lifecycle"));
        }
        BuildToolKind::Gradle => {
            expanded.insert(format!("{root_path}/Tasks"));
            expanded.insert(format!("{root_path}/Tasks/build"));
        }
        BuildToolKind::Node => {
            expanded.insert(format!("{root_path}/Scripts"));
        }
    }
}

fn collect_all_branch_paths(project: &BuildToolProject, expanded: &mut BTreeSet<String>) {
    let root_path = format!("project:{}", project.name);
    expanded.insert(root_path.clone());
    for section in &project.sections {
        let path = if project.tool == BuildToolKind::Maven && section.name == "Profiles" {
            "Profiles".to_owned()
        } else {
            format!("{root_path}/{}", section.name)
        };
        collect_node_branch_paths(section, &path, expanded);
    }
}

fn collect_node_branch_paths(node: &BuildTreeNode, path: &str, expanded: &mut BTreeSet<String>) {
    if !node.children.is_empty() {
        expanded.insert(path.to_owned());
        for child in &node.children {
            let child_path = format!("{path}/{}", child.name);
            collect_node_branch_paths(child, &child_path, expanded);
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "Recursive tree flattening threads path, module context, profiles, and expanded set."
)]
fn push_node_rows(
    node: &BuildTreeNode,
    depth: usize,
    parent: &str,
    path_id: &str,
    active_module: Option<&str>,
    tool: BuildToolKind,
    enabled_profiles: &[String],
    expanded_nodes: &BTreeSet<String>,
    rows: &mut Vec<BuildToolRow>,
) {
    let is_profile = parent == "Profiles";
    let is_module_node = parent == "Modules";
    let module = if is_module_node {
        let module_path = node.detail.as_deref().unwrap_or(&node.name);
        Some(active_module.map_or_else(
            || module_path.to_owned(),
            |parent_path| format!("{parent_path}/{module_path}"),
        ))
    } else {
        active_module.map(str::to_owned)
    };

    let has_children = !node.children.is_empty();
    let is_expanded = has_children && expanded_nodes.contains(path_id);
    let kind = if is_profile {
        BuildRowKind::Profile {
            checked: enabled_profiles.contains(&node.name),
        }
    } else if is_module_node {
        BuildRowKind::ProjectRoot(tool)
    } else if node.runnable {
        BuildRowKind::Goal
    } else if has_children
        || matches!(
            node.name.as_str(),
            "Profiles"
                | "Lifecycle"
                | "Plugins"
                | "Dependencies"
                | "Repositories"
                | "Tasks"
                | "Modules"
                | "Scripts"
        )
    {
        let badged = matches!(
            node.name.as_str(),
            "Profiles" | "Lifecycle" | "Plugins" | "Dependencies" | "Repositories" | "Tasks"
        );
        BuildRowKind::SectionFolder { badged }
    } else {
        BuildRowKind::Metadata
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

    let detail = if is_module_node {
        None
    } else {
        node.detail.clone()
    };

    rows.push(BuildToolRow {
        path_id: path_id.to_owned(),
        depth,
        label: node.name.clone(),
        name: node.name.clone(),
        detail,
        kind,
        has_children,
        is_expanded,
        target,
        runnable: node.runnable || is_profile,
    });

    if is_expanded {
        for child in &node.children {
            let child_path = format!("{path_id}/{}", child.name);
            push_node_rows(
                child,
                depth + 1,
                &node.name,
                &child_path,
                module.as_deref(),
                tool,
                enabled_profiles,
                expanded_nodes,
                rows,
            );
        }
    }
}

impl WorkspaceShell {
    /// Toggles the IntelliJ-style Maven / Gradle panel inside the left dock.
    pub(crate) fn toggle_build_tools_left_dock(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.focus_tiling.exit_for_explicit_tool();
        if self.dock_layout.left_open == Some(DockToolId::BuildTools) {
            self.dock_layout.left_open = None;
            self.dock_layout.focused = FocusedRegion::EditorPane(self.active_pane);
            self.focus_active_editor(window, cx);
        } else {
            let root = self.project.root_owned();
            if self.build_tools.root() != root.as_deref() {
                self.build_tools.reload(root);
            }
            self.dock_layout.left_open = Some(DockToolId::BuildTools);
            self.dock_layout.focused = FocusedRegion::ProjectDock;
            self.focus_dock(FocusedRegion::ProjectDock, window, cx);
        }
        self.emit_save_session(cx);
        cx.notify();
    }

    /// Renders the IntelliJ-style Maven / Gradle panel hosted inside the left dock island.
    pub(crate) fn render_build_tools_dock(
        &self,
        island: Stateful<Div>,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        island.child(self.render_build_tools_content(p, true, cx))
    }

    /// Renders the Maven / Gradle `BuildTools` view inside a center editor host tab (`KOVA-096`).
    pub(crate) fn render_build_tools_view(&self, p: Palette, cx: &Context<'_, Self>) -> AnyElement {
        div()
            .id("center-host-build-tools")
            .flex_1()
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .bg(p.island)
            .child(self.render_build_tools_content(p, false, cx))
            .into_any_element()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "IntelliJ-style Maven/Gradle panel keeps its header, toolbar, and interactive tree rows together."
    )]
    fn render_build_tools_content(
        &self,
        p: Palette,
        show_minimize: bool,
        cx: &Context<'_, Self>,
    ) -> Div {
        let state = &self.build_tools;
        let root = self.project.root_owned();
        let project = state.project.as_ref().filter(|_| state.root == root);
        let title = project.map_or(BUILD_TOOLS_TAB_TITLE, |m| match m.tool {
            BuildToolKind::Maven => "Maven",
            BuildToolKind::Gradle => "Gradle",
            BuildToolKind::Node => "Package Scripts",
        });

        // Row 1: IntelliJ Tool Window title bar ("Maven" / "Gradle" + minimize `—`).
        let mut header_right = div().flex().items_center().gap(px(2.0));
        if show_minimize {
            header_right = header_right.child(
                div()
                    .id("build-tools-minimize")
                    .w(px(22.0))
                    .h(px(22.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .text_color(p.text_muted)
                    .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.toggle_build_tools_left_dock(window, cx);
                    }))
                    .child(crate::dock::project_icons::render_hide_icon(p.text_muted)),
            );
        }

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
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_primary)
                    .child(title),
            )
            .child(header_right);

        // Row 2: IntelliJ Maven/Gradle action toolbar.
        let toolbar = div()
            .h(px(30.0))
            .flex_none()
            .px(px(8.0))
            .flex()
            .items_center()
            .border_b_1()
            .border_color(p.border_subtle)
            .bg(p.island)
            .child(self.build_tools_toolbar(p, project.map(|m| m.tool), cx));

        // Row 3: Expandable IntelliJ tree with double-click execution.
        let body = if project.is_some() {
            let rows = state.visible_rows();
            div()
                .id("build-tools-tree")
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .overflow_scroll()
                .py(px(4.0))
                .children(
                    rows.into_iter()
                        .enumerate()
                        .map(|(index, entry)| self.render_build_tool_row(index, entry, p, cx)),
                )
        } else {
            div()
                .id("build-tools-empty")
                .flex_1()
                .p(px(16.0))
                .text_size(px(11.5))
                .text_color(p.text_muted)
                .child("Open a Maven (pom.xml) or Gradle (build.gradle) project to view goals and tasks.")
        };

        div()
            .flex_1()
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .bg(p.island)
            .child(header)
            .child(toolbar)
            .child(body)
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "Tree depth is a small non-negative integer (< 32)."
    )]
    fn render_build_tool_row(
        &self,
        index: usize,
        entry: BuildToolRow,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let selected = entry.target.as_deref() == self.build_tools.selected.as_deref()
            && entry.target.is_some();
        let indent = 8.0 + (entry.depth as f32) * 16.0;
        let chevron = if entry.has_children {
            if entry.is_expanded { "⌄" } else { "›" }
        } else {
            ""
        };

        let icon = render_row_icon(entry.kind, p);
        let row_bg = if selected {
            rgb_hex(TOGGLE_ACTIVE_BG)
        } else {
            p.island
        };
        let label_color = if selected
            || matches!(
                entry.kind,
                BuildRowKind::ProjectRoot(_)
                    | BuildRowKind::SectionFolder { .. }
                    | BuildRowKind::Goal
            ) {
            p.text_primary
        } else {
            p.text_secondary
        };

        let mut row = div()
            .id(("build-tools-row", index))
            .h(px(24.0))
            .w_full()
            .pl(px(indent))
            .pr(px(8.0))
            .flex()
            .items_center()
            .gap(px(5.0))
            .bg(row_bg)
            .cursor_pointer()
            .hover(move |s| {
                s.bg(if selected {
                    rgb_hex(TOGGLE_ACTIVE_BG)
                } else {
                    p.hover
                })
            })
            .child(
                div()
                    .w(px(12.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(chevron),
            )
            .child(icon)
            .child(
                div()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(12.0))
                    .text_color(label_color)
                    .child(entry.name),
            );

        if let Some(detail) = entry.detail {
            row = row.child(
                div()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(detail),
            );
        }

        let path_id = entry.path_id;
        let has_children = entry.has_children;
        let runnable = entry.runnable;
        let target = entry.target;

        row.on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
            if runnable {
                if let Some(profile) = target.as_deref().and_then(|t| t.strip_prefix("profile:")) {
                    this.build_tools.toggle_profile(profile);
                    cx.notify();
                    return;
                }
                this.build_tools.selected.clone_from(&target);
                if event.click_count() >= 2 {
                    this.run_build_tool(false, cx);
                } else {
                    cx.notify();
                }
            } else if has_children {
                this.build_tools.toggle_node(&path_id);
                cx.notify();
            }
        }))
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Maven/Gradle action toolbar keeps Reload, Refresh/Sources, Run, Debug, Offline, Skip Tests, and Expand/Collapse together"
    )]
    fn build_tools_toolbar(
        &self,
        p: Palette,
        tool: Option<BuildToolKind>,
        cx: &Context<'_, Self>,
    ) -> Div {
        let icon_btn = |id: &'static str, label: &'static str, active: bool, tint: Option<Hsla>| {
            let fg = tint.unwrap_or(if active {
                rgb_hex(FOLDER_BADGE_BLUE)
            } else {
                p.text_secondary
            });
            let mut btn = div()
                .id(SharedString::from(format!("bt-tb-{id}")))
                .w(px(24.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .cursor_pointer()
                .text_color(fg)
                .text_size(px(12.5))
                .hover(move |style| style.bg(p.hover).text_color(p.text_primary))
                .child(label);
            if active {
                btn = btn.bg(rgb_hex(TOGGLE_ACTIVE_BG));
            }
            btn
        };
        let sep = || div().w(px(1.0)).h(px(14.0)).mx(px(4.0)).bg(p.border_subtle);

        let has_target = self.build_tools.selected.is_some();
        let run_tint = if has_target {
            Some(rgb_hex(RUN_GREEN))
        } else {
            Some(p.text_muted)
        };

        let mut bar = div().flex().items_center().gap(px(2.0)).child(
            icon_btn("reload", "↻", false, None).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    let root = this.project.root_owned();
                    this.build_tools.reload(root);
                    if this.build_tools.project().map(|p| p.tool) == Some(BuildToolKind::Gradle)
                        && let Some(gradle_root) = this.build_tools.execution_root()
                    {
                        this.spawn_gradle_live_task_refresh(gradle_root, cx);
                    }
                    cx.notify();
                },
            )),
        );

        if tool == Some(BuildToolKind::Maven) {
            bar = bar.child(icon_btn("sources", "↓", false, None).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.run_build_tool(true, cx);
                },
            )));
        } else if tool == Some(BuildToolKind::Gradle) {
            bar = bar
                .child(
                    icon_btn("refresh-deps", "↓", false, None).on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            this.run_gradle_refresh_dependencies(cx);
                        },
                    )),
                )
                .child(
                    icon_btn("debug-jvm", "🐞", false, None).on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            this.run_gradle_debug_task(cx);
                        },
                    )),
                );
        }

        bar.child(sep())
            .child(icon_btn("run", "▶", false, run_tint).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.run_build_tool(false, cx);
                },
            )))
            .child(
                icon_btn("offline", "☁", self.build_tools.offline, None).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.build_tools.toggle_offline();
                        cx.notify();
                    },
                )),
            )
            .child(
                icon_btn("skip-tests", "⊘", self.build_tools.skip_tests, None).on_click(
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.build_tools.toggle_skip_tests();
                        cx.notify();
                    }),
                ),
            )
            .child(sep())
            .child(icon_btn("expand", "⌄", false, None).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.build_tools.expand_all();
                    cx.notify();
                },
            )))
            .child(icon_btn("collapse", "⌃", false, None).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.build_tools.collapse_all();
                    cx.notify();
                },
            )))
    }

    fn spawn_gradle_live_task_refresh(&self, root: PathBuf, cx: &mut Context<'_, Self>) {
        let offline = self.build_tools.offline;
        let task = cx.background_executor().spawn(async move {
            let mut cmd = build_tool_command(
                &root,
                BuildToolKind::Gradle,
                "tasks",
                &BuildCommandOptions {
                    offline,
                    ..BuildCommandOptions::default()
                },
            );
            cmd.args.push("--all".to_owned());
            cmd.args.push("--console=plain".to_owned());
            let output = std::process::Command::new(&cmd.program)
                .args(&cmd.args)
                .current_dir(&cmd.working_directory)
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let discovered = parse_gradle_tasks_output(&stdout);
            (!discovered.is_empty()).then_some((root, discovered))
        });
        cx.spawn(async move |this, cx| {
            if let Some((root, discovered)) = task.await {
                drop(this.update(cx, |this, cx| {
                    this.build_tools.merge_live_gradle_tasks(&root, discovered);
                    cx.notify();
                }));
            }
        })
        .detach();
    }

    fn run_gradle_refresh_dependencies(&mut self, cx: &mut Context<'_, Self>) {
        let Some(root) = self
            .build_tools
            .execution_root()
            .or_else(|| self.project.root_owned())
        else {
            return;
        };
        let mut command = build_tool_command(
            &root,
            BuildToolKind::Gradle,
            "dependencies",
            &self.build_tools.options(false),
        );
        command.args.push("--refresh-dependencies".to_owned());
        self.launch_build_command_run(
            root,
            "Gradle --refresh-dependencies".to_owned(),
            command,
            BTreeMap::new(),
            cx,
        );
        cx.notify();
    }

    fn run_gradle_debug_task(&mut self, cx: &mut Context<'_, Self>) {
        let Some(root) = self
            .build_tools
            .execution_root()
            .or_else(|| self.project.root_owned())
        else {
            return;
        };
        let target = self
            .build_tools
            .selected
            .clone()
            .unwrap_or_else(|| "test".to_owned());
        let command = gradle_debug_command(&root, &target, &self.build_tools.options(false));
        self.launch_build_command_run(
            root,
            format!("Gradle Debug {target} (--debug-jvm)"),
            command,
            BTreeMap::new(),
            cx,
        );
        cx.notify();
    }

    fn run_build_tool(&mut self, download_sources: bool, cx: &mut Context<'_, Self>) {
        let Some(root) = self
            .build_tools
            .execution_root()
            .or_else(|| self.project.root_owned())
        else {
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
            self.run_node_script_as_project_run_in_dir(root, None, &target, BTreeMap::new(), cx);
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

fn render_row_icon(kind: BuildRowKind, p: Palette) -> AnyElement {
    match kind {
        BuildRowKind::ProjectRoot(BuildToolKind::Maven) => div()
            .w(px(16.0))
            .h(px(16.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(13.0))
            .font_weight(FontWeight::BOLD)
            .italic()
            .text_color(rgb_hex(MAVEN_BLUE))
            .child("m")
            .into_any_element(),
        BuildRowKind::ProjectRoot(BuildToolKind::Gradle) => div()
            .w(px(16.0))
            .h(px(16.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.0))
            .font_weight(FontWeight::BOLD)
            .text_color(rgb_hex(GRADLE_TEAL))
            .child("G")
            .into_any_element(),
        BuildRowKind::ProjectRoot(BuildToolKind::Node) => div()
            .w(px(16.0))
            .h(px(16.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.0))
            .font_weight(FontWeight::BOLD)
            .text_color(rgb_hex(RUN_GREEN))
            .child("N")
            .into_any_element(),
        BuildRowKind::SectionFolder { badged } => {
            let folder_color = p.text_secondary;
            let badge_color = rgb_hex(FOLDER_BADGE_BLUE);
            vector_icon(16.0, 16.0, move |ox, oy, window| {
                paint_folder_outline(ox, oy, window, 1.25, folder_color);
                if badged {
                    paint_rounded_rect(window, (ox, oy), (10.2, 9.8, 4.4, 4.4), 2.2, badge_color);
                }
            })
        }
        BuildRowKind::Goal => {
            let gear_color = p.text_secondary;
            vector_icon(16.0, 16.0, move |ox, oy, window| {
                paint_gear_icon(ox, oy, window, gear_color);
            })
        }
        BuildRowKind::Profile { checked } => div()
            .w(px(16.0))
            .h(px(16.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.0))
            .text_color(if checked {
                rgb_hex(FOLDER_BADGE_BLUE)
            } else {
                p.text_muted
            })
            .child(if checked { "☑" } else { "☐" })
            .into_any_element(),
        BuildRowKind::Metadata => {
            let dot_color = p.text_muted;
            vector_icon(16.0, 16.0, move |ox, oy, window| {
                paint_outlined_rounded_rect(
                    window,
                    (ox, oy),
                    (4.5, 4.5, 7.0, 7.0),
                    1.5,
                    1.2,
                    dot_color,
                );
            })
        }
    }
}

/// Paints an IntelliJ-style `16×16 px` gear glyph for Maven goals and Gradle tasks.
fn paint_gear_icon(ox: f32, oy: f32, window: &mut Window, color: Hsla) {
    // Inner center ring.
    paint_outlined_rounded_rect(window, (ox, oy), (6.0, 6.0, 4.0, 4.0), 2.0, 1.25, color);
    // Outer body ring.
    paint_outlined_rounded_rect(window, (ox, oy), (4.0, 4.0, 8.0, 8.0), 4.0, 1.2, color);
    // 8 radial teeth (N, S, E, W, and diagonals).
    stroke_segments(
        window,
        1.45,
        color,
        &[
            &[(8.0, 2.1), (8.0, 4.0)],
            &[(8.0, 12.0), (8.0, 13.9)],
            &[(2.1, 8.0), (4.0, 8.0)],
            &[(12.0, 8.0), (13.9, 8.0)],
            &[(3.8, 3.8), (5.2, 5.2)],
            &[(10.8, 10.8), (12.2, 12.2)],
            &[(12.2, 3.8), (10.8, 5.2)],
            &[(5.2, 10.8), (3.8, 12.2)],
        ],
        ox,
        oy,
    );
}

/// Paints a crisp `16×16 px` Maven (`m`) or Gradle (`G`) icon for the Tool Stripe.
#[must_use]
pub fn render_build_tool_stripe_icon(tool: BuildToolKind, color: Hsla) -> AnyElement {
    match tool {
        BuildToolKind::Maven => div()
            .w(px(16.0))
            .h(px(16.0))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(14.0))
            .font_weight(FontWeight::BOLD)
            .italic()
            .text_color(color)
            .child("m")
            .into_any_element(),
        BuildToolKind::Gradle => vector_icon(16.0, 16.0, move |ox, oy, window| {
            let mut builder = PathBuilder::stroke(px(1.5));
            // Stylized 'G' arc matching Gradle's emblem silhouette.
            builder.move_to(pt(ox, oy, 12.2, 5.0));
            builder.cubic_bezier_to(
                pt(ox, oy, 4.2, 5.0),
                pt(ox, oy, 10.2, 2.2),
                pt(ox, oy, 5.8, 2.2),
            );
            builder.cubic_bezier_to(
                pt(ox, oy, 4.2, 11.2),
                pt(ox, oy, 2.4, 6.8),
                pt(ox, oy, 2.4, 9.6),
            );
            builder.cubic_bezier_to(
                pt(ox, oy, 12.4, 11.0),
                pt(ox, oy, 6.2, 13.8),
                pt(ox, oy, 10.6, 13.8),
            );
            builder.line_to(pt(ox, oy, 12.4, 8.2));
            builder.line_to(pt(ox, oy, 8.4, 8.2));
            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        }),
        BuildToolKind::Node => div()
            .w(px(16.0))
            .h(px(16.0))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.0))
            .font_weight(FontWeight::BOLD)
            .text_color(color)
            .child("N")
            .into_any_element(),
    }
}

fn flatten_build_tree(
    nodes: &[BuildTreeNode],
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
            path_id: format!("{parent}/{}", node.name),
            depth,
            label,
            name: node.name.clone(),
            detail: node.detail.clone(),
            kind: if node.runnable {
                BuildRowKind::Goal
            } else {
                BuildRowKind::SectionFolder { badged: false }
            },
            has_children: !node.children.is_empty(),
            is_expanded: !node.children.is_empty(),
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
    use super::{BuildRowKind, BuildToolStripeIcon, flatten_build_tree, stripe_icon_for};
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
    fn maven_visible_rows_default_expand_project_and_lifecycle_like_intellij() {
        let root =
            std::env::temp_dir().join(format!("kova-ui-maven-visible-rows-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("create temp maven project");
        std::fs::write(
            root.join("pom.xml"),
            r"<project>
                <artifactId>kitchen-management-api</artifactId>
                <profiles><profile><id>local</id></profile></profiles>
                <build><plugins><plugin>
                    <groupId>org.springframework.boot</groupId>
                    <artifactId>spring-boot-maven-plugin</artifactId>
                </plugin></plugins></build>
            </project>",
        )
        .expect("write pom.xml");

        let mut state = super::BuildToolsState::default();
        state.reload(Some(root.clone()));
        let rows = state.visible_rows();

        assert_eq!(rows[0].name, "Profiles");
        assert!(!rows[0].is_expanded);
        assert_eq!(rows[1].name, "kitchen-management-api");
        assert_eq!(
            rows[1].kind,
            BuildRowKind::ProjectRoot(BuildToolKind::Maven)
        );
        assert!(rows[1].is_expanded);
        assert!(rows.iter().any(|r| r.name == "Lifecycle" && r.is_expanded));
        assert!(rows.iter().any(|r| r.name == "clean" && r.runnable));
        assert!(rows.iter().any(|r| r.name == "install" && r.runnable));
        assert!(rows.iter().any(|r| r.name == "Plugins" && !r.is_expanded));

        // Expanding Plugins reveals spring-boot and its default goals.
        let plugins_path = rows
            .iter()
            .find(|r| r.name == "Plugins")
            .expect("Plugins row")
            .path_id
            .clone();
        assert!(state.toggle_node(&plugins_path));
        let rows_after = state.visible_rows();
        let sb_path = rows_after
            .iter()
            .find(|r| r.name.starts_with("spring-boot"))
            .expect("spring-boot plugin row")
            .path_id
            .clone();
        assert!(state.toggle_node(&sb_path));
        let rows_with_goals = state.visible_rows();
        assert!(
            rows_with_goals
                .iter()
                .any(|r| r.name == "spring-boot:run" && r.runnable)
        );

        std::fs::remove_dir_all(&root).expect("cleanup temp maven project");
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
