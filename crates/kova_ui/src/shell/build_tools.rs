//! Maven / Gradle right dock and its local toolbar state (`KOVA-087`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement as _, IntoElement, ParentElement as _,
    Stateful, StatefulInteractiveElement as _, Styled as _, div, px,
};
use kova_core::{
    BuildCommandOptions, BuildToolKind, BuildToolProject, build_tool_command,
    parse_build_tool_project,
};

use super::{Palette, WorkspaceShell};
use crate::dock::{BuildLogKind, DockToolId};

/// Build-system-specific glyph shown for the Build Tools stripe button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BuildToolStripeIcon {
    /// Maven's lowercase `m` mark.
    Maven,
    /// Gradle's elephant mark.
    Gradle,
    /// Generic symbol while no build project is detected.
    Generic,
}

pub(super) const fn stripe_icon_for(tool: Option<BuildToolKind>) -> BuildToolStripeIcon {
    match tool {
        Some(BuildToolKind::Maven) => BuildToolStripeIcon::Maven,
        Some(BuildToolKind::Gradle) => BuildToolStripeIcon::Gradle,
        None => BuildToolStripeIcon::Generic,
    }
}

pub(super) fn render_build_tool_stripe_icon(
    icon: BuildToolStripeIcon,
    color: gpui::Hsla,
) -> AnyElement {
    let glyph = match icon {
        BuildToolStripeIcon::Maven => "m",
        BuildToolStripeIcon::Gradle => "🐘",
        BuildToolStripeIcon::Generic => "⌘",
    };
    div()
        .size(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(13.0))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(color)
        .child(glyph)
        .into_any_element()
}

#[derive(Debug, Clone, Default)]
pub(super) struct BuildToolsState {
    root: Option<PathBuf>,
    project: Option<BuildToolProject>,
    selected: Option<String>,
    enabled_profiles: Vec<String>,
    offline: bool,
    skip_tests: bool,
    expanded: bool,
}

impl BuildToolsState {
    pub(super) fn stripe_icon(&self, root: Option<&Path>) -> BuildToolStripeIcon {
        let tool = self
            .project
            .as_ref()
            .filter(|_| self.root.as_deref() == root)
            .map(|project| project.tool);
        stripe_icon_for(tool)
    }

    pub(super) fn reload(&mut self, root: Option<PathBuf>) {
        self.project = root.as_deref().and_then(parse_build_tool_project);
        self.root = root;
        self.selected = None;
        self.enabled_profiles.clear();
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
    #[allow(
        clippy::too_many_lines,
        reason = "The compact tool window keeps its tree rendering and row interaction together."
    )]
    pub(crate) fn render_build_tools_dock(
        &self,
        island: Stateful<Div>,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let state = &self.build_tools;
        let root = self.project.root_owned();
        let project = state.project.as_ref().filter(|_| state.root == root);
        let title = project.map_or("Maven / Gradle", |m| match m.tool {
            BuildToolKind::Maven => "Maven",
            BuildToolKind::Gradle => "Gradle",
        });
        let header = div()
            .h(px(32.0))
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(p.border_subtle)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(p.text_primary)
                    .child(title),
            )
            .child(self.build_tools_toolbar(p, cx));
        let body =
            if let Some(project) = project {
                let mut rows = Vec::new();
                if state.expanded {
                    flatten_build_tree(
                        &project.sections,
                        0,
                        "",
                        None,
                        &self.build_tools.enabled_profiles,
                        &mut rows,
                    );
                } else {
                    for section in &project.sections {
                        rows.push((section.name.clone(), None, false));
                        if section.name == "Modules" {
                            rows.extend(
                                section
                                    .children
                                    .iter()
                                    .map(|module| (format!("  {}", module.name), None, false)),
                            );
                        }
                    }
                }
                div()
                    .id("build-tools-tree")
                    .flex_1()
                    .w_full()
                    .overflow_y_scroll()
                    .children(rows.into_iter().enumerate().map(
                        |(index, (label, target, runnable))| {
                            let selected = target.as_deref() == state.selected.as_deref();
                            let mut row = div()
                                .id(("build-tools-row", index))
                                .h(px(24.0))
                                .px(px(8.0))
                                .flex()
                                .items_center()
                                .text_size(px(11.0))
                                .text_color(if selected {
                                    p.text_primary
                                } else {
                                    p.text_secondary
                                })
                                .bg(if selected { p.active } else { p.island })
                                .child(label);
                            if runnable {
                                row = row.cursor_pointer().on_click(cx.listener(
                                    move |this, _: &ClickEvent, _, cx| {
                                        if let Some(profile) = target
                                            .as_deref()
                                            .and_then(|t| t.strip_prefix("profile:"))
                                        {
                                            let profile = profile.to_owned();
                                            if let Some(index) = this
                                                .build_tools
                                                .enabled_profiles
                                                .iter()
                                                .position(|p| p == &profile)
                                            {
                                                this.build_tools.enabled_profiles.remove(index);
                                            } else {
                                                this.build_tools.enabled_profiles.push(profile);
                                            }
                                        } else {
                                            this.build_tools.selected.clone_from(&target);
                                        }
                                        cx.notify();
                                    },
                                ));
                            }
                            row
                        },
                    ))
            } else {
                div()
                    .id("build-tools-empty")
                    .flex_1()
                    .p(px(12.0))
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child("Open a project containing pom.xml or build.gradle(.kts)")
            };
        island.child(header).child(body)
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
                    this.build_tools.offline = !this.build_tools.offline;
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
                    this.build_tools.skip_tests = !this.build_tools.skip_tests;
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
        if download_sources && project.tool == BuildToolKind::Gradle {
            self.bottom_panel.append_build_log(
                "Download Sources is not supported for Gradle projects",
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
        let command = build_tool_command(
            &root,
            project.tool,
            &target,
            &self.build_tools.options(download_sources),
        );
        self.next_build_run_id = self.next_build_run_id.saturating_add(1);
        let run_id = self.next_build_run_id;
        let label = format!(
            "{} {target}",
            if project.tool == BuildToolKind::Maven {
                "Maven"
            } else {
                "Gradle"
            }
        );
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
    rows: &mut Vec<(String, Option<String>, bool)>,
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
        rows.push((label, target, node.runnable || is_profile));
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
        assert_eq!(stripe_icon_for(None), BuildToolStripeIcon::Generic);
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

        assert!(rows.iter().any(|(label, target, runnable)| {
            label.contains("compiler:compile")
                && target.as_deref() == Some("module:modules/app::compiler:compile")
                && *runnable
        }));
    }
}
