//! Expandable left Project & Worktree sidebar (`204 px`, collapsible to the `48 px` icon rail).
//!
//! Displays every open project with an expand/collapse chevron (`▾` / `▸`) revealing its nested
//! Git worktrees (`⌂ main BASE`, linked worktrees with cool accent dots, changed-file counts,
//! terminal attention badges, right-click context menus, and `+ Worktree`).

use std::path::{Path, PathBuf};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AppContext as _, ClickEvent, Context, Div, FontWeight, InteractiveElement as _,
    IntoElement as _, MouseButton, MouseDownEvent, ParentElement as _, Stateful,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use kova_core::{BuildSystemKind, ProjectId, WorktreeId};
use kova_theme::RgbaColor;
use kova_tools::git::{GitRepository, WorktreeRole};

use super::finish_menu::FinishActionKind;
use super::worktree_bar::{WorktreeAccentSlot, WorktreeBarItem, WorktreeHostCommand};
use super::{Palette, ProjectRailContextMenu, WorkspaceShell, rgb_hex};
use crate::dock::{ProjectRailEntry, ProjectRailTooltip};
use crate::document::StatusKind;
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Floating right-click context menu for a linked worktree row inside the left `PROJECTS` tree.
#[derive(Debug, Clone)]
pub(super) struct SidebarWorktreeContextMenu {
    pub(super) project_root: PathBuf,
    pub(super) worktree_root: PathBuf,
    pub(super) branch: String,
    pub(super) is_active_project: bool,
    pub(super) project_id: Option<ProjectId>,
    pub(super) worktree_id: Option<WorktreeId>,
    pub(super) position: gpui::Point<gpui::Pixels>,
}

/// Lightweight cached worktree entry for non-active projects expanded in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SidebarWorktreeEntry {
    pub(super) branch: String,
    pub(super) root_path: PathBuf,
    pub(super) is_main_base: bool,
    pub(super) accent: WorktreeAccentSlot,
}

impl WorkspaceShell {
    /// Synchronizes the sidebar worktree cache from the active project's live `worktree_bar` items
    /// and fulfills any `pending_worktree_switch` requested from a non-active project row.
    pub(super) fn sync_sidebar_worktrees_from_active(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(root) = self.canonical_project_root() {
            let items = self.worktree_bar.items();
            if !items.is_empty() {
                let cached: Vec<SidebarWorktreeEntry> = items
                    .iter()
                    .map(|item| SidebarWorktreeEntry {
                        branch: item.branch.clone(),
                        root_path: item.root_path.clone().unwrap_or_else(|| root.to_path_buf()),
                        is_main_base: item.is_main_base,
                        accent: item.accent,
                    })
                    .collect();
                self.sidebar_worktrees_cache
                    .insert(root.to_path_buf(), cached);
            }
        }
        if let Some(target_root) = self.pending_worktree_switch.clone() {
            let match_cmd = self.worktree_bar.items().iter().find_map(|item| {
                let matches = item.root_path.as_deref() == Some(target_root.as_path());
                matches.then(|| WorktreeHostCommand::SelectWorktree {
                    project_id: item.project_id.clone(),
                    worktree_id: item.worktree_id.clone(),
                })
            });
            if let Some(cmd) = match_cmd {
                self.pending_worktree_switch = None;
                self.emit_worktree_command(cmd);
                cx.notify();
            }
        }
    }

    /// Loads Git worktrees for a non-active project on a background thread so expanding it in the
    /// sidebar never blocks the UI thread.
    pub(super) fn load_sidebar_worktrees_async(
        &mut self,
        project_root: PathBuf,
        cx: &mut Context<'_, Self>,
    ) {
        if self.sidebar_worktrees_loading.contains(&project_root) {
            return;
        }
        self.sidebar_worktrees_loading.insert(project_root.clone());
        let bg = cx.background_executor().clone();
        let root_for_task = project_root.clone();
        let task = bg.spawn(async move {
            let Ok(repo) = GitRepository::discover(&root_for_task) else {
                return Vec::new();
            };
            let Ok(entries) = repo.list_worktrees() else {
                return Vec::new();
            };
            let mut linked_idx = 0usize;
            entries
                .into_iter()
                .map(|entry| {
                    let is_main_base = entry.role == WorktreeRole::MainBase;
                    let accent = if is_main_base {
                        WorktreeAccentSlot::Main
                    } else {
                        let slot = WorktreeAccentSlot::for_linked_index(linked_idx);
                        linked_idx += 1;
                        slot
                    };
                    let branch = entry.head.as_ref().map_or_else(
                        || {
                            entry.root.file_name().map_or_else(
                                || "main".to_owned(),
                                |n| n.to_string_lossy().into_owned(),
                            )
                        },
                        |h| h.label().to_owned(),
                    );
                    SidebarWorktreeEntry {
                        branch,
                        root_path: entry.root,
                        is_main_base,
                        accent,
                    }
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let entries = task.await;
            drop(this.update(cx, |shell, cx| {
                shell.sidebar_worktrees_loading.remove(&project_root);
                shell.sidebar_worktrees_cache.insert(project_root, entries);
                cx.notify();
            }));
        })
        .detach();
    }

    /// Renders the expanded `204 px` Project & Worktree sidebar with collapsible projects, nested
    /// worktree rows, `+ Worktree`, and the compact horizontal tool stripe at the bottom.
    pub(super) fn render_expanded_project_sidebar(
        &self,
        p: Palette,
        horizontal_tool_stripe: Div,
        cx: &Context<'_, Self>,
    ) -> Div {
        let theme = cx.global::<KovaTheme>();
        let dock_bg = hsla_from_rgba(theme.surfaces().canvas);
        let project_sections: Vec<AnyElement> = self
            .project_rail
            .entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| self.render_sidebar_project_group(idx, entry, p, cx))
            .collect();

        div()
            .w(px(self.project_sidebar_width_px))
            .h_full()
            .flex_none()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(dock_bg)
            .border_r_1()
            .border_color(p.border_subtle)
            .child(Self::render_sidebar_header(p, cx))
            .child(
                div()
                    .id("project-sidebar-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .px(px(8.0))
                    .py(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .children(project_sections),
            )
            .child(
                div()
                    .flex_none()
                    .w_full()
                    .px(px(8.0))
                    .py(px(8.0))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .child(horizontal_tool_stripe),
            )
    }

    fn render_sidebar_header(p: Palette, cx: &Context<'_, Self>) -> Div {
        let plus_icon =
            crate::dock::project_icons::vector_icon(12.0, 12.0, move |ox, oy, window| {
                crate::dock::project_icons::stroke_segments(
                    window,
                    1.4,
                    p.text_muted,
                    &[&[(6.0, 2.2), (6.0, 9.8)], &[(2.2, 6.0), (9.8, 6.0)]],
                    ox,
                    oy,
                );
            });
        div()
            .flex_none()
            .h(px(34.0))
            .w_full()
            .px(px(10.0))
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_muted)
                    .child("PROJECTS"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(3.0))
                    .child(
                        div()
                            .id("project-sidebar-add-project")
                            .w(px(24.0))
                            .h(px(24.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.hover))
                            .on_click(cx.listener(|_this, _: &ClickEvent, window, cx| {
                                window.defer(cx, |window, cx| {
                                    window.dispatch_action(
                                        Box::new(crate::app_menu::OpenProject),
                                        cx,
                                    );
                                });
                            }))
                            .child(plus_icon),
                    )
                    .child(
                        div()
                            .id("project-sidebar-collapse")
                            .w(px(24.0))
                            .h(px(24.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.hover))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.project_rail.toggle_sidebar_collapsed();
                                cx.notify();
                            }))
                            .child(render_sidebar_collapse_icon(p.text_muted)),
                    ),
            )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders one expandable project row with its nested worktree children"
    )]
    fn render_sidebar_project_group(
        &self,
        idx: usize,
        entry: &ProjectRailEntry,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.global::<KovaTheme>();
        let is_active = entry.is_active;
        let is_expanded = self.project_rail.is_project_expanded(&entry.root);
        let blocked_count = self
            .blocked_queue
            .items()
            .iter()
            .filter(|item| item.project_name == entry.name)
            .count()
            + self.project_terminal_attention_count(&entry.root, cx);
        let attention_amber = hsla_from_rgba(theme.status().blocked_staging);
        let status_dot_color = if blocked_count > 0 {
            attention_amber
        } else {
            entry.status.badge_color(theme)
        };
        let stack_icon = render_sidebar_stack_icon(entry.stack, &entry.name, theme);
        let tooltip_entry = entry.clone();
        let root_for_chevron = entry.root.clone();
        let root_for_click = entry.root.clone();
        let root_for_ctx = entry.root.clone();

        let chevron = div()
            .id(("project-sidebar-chevron", idx))
            .w(px(18.0))
            .h(px(22.0))
            .flex_none()
            .rounded(px(4.0))
            .flex()
            .items_center()
            .justify_center()
            .hover(move |s| s.bg(p.hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    let expanded = this.project_rail.toggle_project_expanded(&root_for_chevron);
                    if expanded
                        && !is_active
                        && !this.sidebar_worktrees_cache.contains_key(&root_for_chevron)
                    {
                        this.load_sidebar_worktrees_async(root_for_chevron.clone(), cx);
                    }
                    cx.notify();
                }),
            )
            .child(render_sidebar_chevron_icon(is_expanded, p.text_muted));

        let mut header_row = div()
            .id(("project-sidebar-row", idx))
            .relative()
            .w_full()
            .h(px(34.0))
            .px(px(6.0))
            .rounded(px(7.0))
            .bg(if is_active {
                p.active
            } else {
                gpui::transparent_black()
            })
            .hover(move |s| s.bg(p.hover))
            .flex()
            .items_center()
            .gap(px(7.0))
            .cursor_pointer()
            .tooltip(move |_window, cx| {
                let tip = ProjectRailTooltip::new(&tooltip_entry, cx.global::<KovaTheme>());
                cx.new(|_| tip).into()
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                if is_active {
                    this.project_rail.toggle_project_expanded(&root_for_click);
                    cx.notify();
                } else {
                    this.project_rail.expand_project(&root_for_click);
                    this.switch_project_from_rail(root_for_click.clone(), window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    this.project_rail_menu_bounds.set(None);
                    this.project_rail_context_menu = Some(ProjectRailContextMenu {
                        root: root_for_ctx.clone(),
                        is_active,
                        position: event.position,
                    });
                    cx.notify();
                }),
            )
            .when(is_active, |el| {
                el.child(
                    div()
                        .absolute()
                        .left(px(0.0))
                        .top(px(7.0))
                        .w(px(2.5))
                        .h(px(20.0))
                        .rounded_r(px(2.0))
                        .bg(p.tab_indicator),
                )
            })
            .child(chevron)
            .child(stack_icon)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .pr(px(6.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.5))
                    .font_weight(if is_active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if is_active {
                        p.text_primary
                    } else {
                        p.text_secondary
                    })
                    .child(entry.name.clone()),
            );

        if blocked_count > 0 {
            header_row = header_row.child(
                div()
                    .flex_none()
                    .mr(px(2.0))
                    .px(px(4.0))
                    .h(px(15.0))
                    .rounded(px(7.0))
                    .bg(attention_amber)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(9.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb_hex(0x0E_10_14))
                    .child(blocked_count.to_string()),
            );
        } else {
            header_row = header_row.child(
                div()
                    .flex_none()
                    .mr(px(2.0))
                    .w(px(6.0))
                    .h(px(6.0))
                    .rounded(px(3.0))
                    .bg(status_dot_color),
            );
        }

        let mut group = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(header_row);
        if is_expanded {
            group = group.child(self.render_sidebar_worktree_children(idx, entry, p, cx));
        }
        group.into_any_element()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders active/cached worktree rows, loading placeholder, and New Worktree button inside indented guide container"
    )]
    fn render_sidebar_worktree_children(
        &self,
        project_idx: usize,
        entry: &ProjectRailEntry,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let mut list = div()
            .flex_1()
            .min_w(px(0.0))
            .pl(px(8.0))
            .border_l_1()
            .border_color(p.border_subtle)
            .flex()
            .flex_col()
            .gap(px(3.0));

        if entry.is_active {
            let items = self.worktree_bar.items();
            if items.is_empty() {
                list = list.child(self.render_sidebar_fallback_base_row(
                    project_idx,
                    &entry.active_worktree,
                    p,
                    cx,
                ));
            } else {
                for (wt_idx, item) in items.iter().enumerate() {
                    list = list.child(self.render_sidebar_active_worktree_row(
                        project_idx,
                        wt_idx,
                        item,
                        p,
                        cx,
                    ));
                }
            }
            let add_icon =
                crate::dock::project_icons::vector_icon(10.0, 10.0, move |ox, oy, window| {
                    crate::dock::project_icons::stroke_segments(
                        window,
                        1.3,
                        p.text_muted,
                        &[&[(5.0, 2.0), (5.0, 8.0)], &[(2.0, 5.0), (8.0, 5.0)]],
                        ox,
                        oy,
                    );
                });
            list = list.child(
                div()
                    .id(("project-sidebar-add-wt", project_idx))
                    .w_full()
                    .h(px(26.0))
                    .px(px(7.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(11.5))
                    .text_color(p.text_muted)
                    .cursor_pointer()
                    .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_new_task_modal(cx);
                            if this.new_task_modal.is_some() {
                                window.focus(&this.focus_handle);
                            }
                        }),
                    )
                    .child(add_icon)
                    .child("New Worktree"),
            );
        } else if let Some(cached) = self.sidebar_worktrees_cache.get(&entry.root) {
            if cached.is_empty() {
                list = list.child(self.render_sidebar_inactive_worktree_row(
                    project_idx,
                    0,
                    &entry.root,
                    &SidebarWorktreeEntry {
                        branch: entry.active_worktree.clone(),
                        root_path: entry.root.clone(),
                        is_main_base: true,
                        accent: WorktreeAccentSlot::Main,
                    },
                    p,
                    cx,
                ));
            } else {
                for (wt_idx, wt) in cached.iter().enumerate() {
                    list = list.child(self.render_sidebar_inactive_worktree_row(
                        project_idx,
                        wt_idx,
                        &entry.root,
                        wt,
                        p,
                        cx,
                    ));
                }
            }
        } else {
            let loading_label = if self.sidebar_worktrees_loading.contains(&entry.root) {
                "Loading worktrees…"
            } else {
                "Click to load worktrees"
            };
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(3.0))
                    .text_size(px(10.5))
                    .text_color(p.text_muted)
                    .child(loading_label),
            );
        }
        div()
            .w_full()
            .pl(px(14.0))
            .pt(px(2.0))
            .pb(px(2.0))
            .flex()
            .child(list)
    }

    fn render_sidebar_fallback_base_row(
        &self,
        project_idx: usize,
        branch: &str,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let _ = self;
        div()
            .id(("sidebar-wt-fallback", project_idx))
            .w_full()
            .h(px(28.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .bg(p.island)
            .flex()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(p.hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.toggle_branches_popup(window, cx);
                }),
            )
            .child(render_sidebar_branch_icon(p.text_secondary))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_primary)
                    .child(branch.to_owned()),
            )
            .child(
                div()
                    .flex_none()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(p.hover)
                    .text_size(px(9.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_muted)
                    .child("BASE"),
            )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders one live worktree row inside the active project in the sidebar"
    )]
    fn render_sidebar_active_worktree_row(
        &self,
        project_idx: usize,
        wt_idx: usize,
        item: &WorktreeBarItem,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<KovaTheme>();
        let is_active = self.worktree_bar.active_worktree_id() == Some(&item.worktree_id);
        let accent_color = hsla_from_rgba(item.accent.color(theme.worktree()));
        let attention_amber = hsla_from_rgba(theme.status().blocked_staging);
        let terminal_attention = item
            .root_path
            .as_deref()
            .map_or(0, |root| self.worktree_attention_count(root, cx));
        let project_id = item.project_id.clone();
        let worktree_id = item.worktree_id.clone();
        let ctx_project_id = item.project_id.clone();
        let ctx_worktree_id = item.worktree_id.clone();
        let ctx_project_root = self
            .canonical_project_root()
            .map_or_else(PathBuf::new, Path::to_path_buf);
        let ctx_worktree_root = item
            .root_path
            .clone()
            .unwrap_or_else(|| ctx_project_root.clone());
        let ctx_branch = item.branch.clone();
        let is_main_base = item.is_main_base;

        let mut row = div()
            .id(("sidebar-active-wt", project_idx * 1000 + wt_idx))
            .w_full()
            .h(px(28.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .bg(if is_active {
                p.island
            } else {
                gpui::transparent_black()
            })
            .when(is_active, |el| el.border_l_2().border_color(accent_color))
            .hover(move |s| s.bg(p.hover))
            .flex()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.worktree_bar.close_item_menu();
                    this.worktree_bar.close_overflow_menu();
                    if is_main_base && is_active {
                        this.toggle_branches_popup(window, cx);
                    } else {
                        this.emit_worktree_command(WorktreeHostCommand::SelectWorktree {
                            project_id: project_id.clone(),
                            worktree_id: worktree_id.clone(),
                        });
                    }
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if is_main_base {
                        return;
                    }
                    cx.stop_propagation();
                    this.finish_menu.close();
                    this.worktree_bar.close_item_menu();
                    this.worktree_bar.close_overflow_menu();
                    this.project_rail_context_menu = None;
                    this.sidebar_worktree_menu_bounds.set(None);
                    this.sidebar_worktree_context_menu = Some(SidebarWorktreeContextMenu {
                        project_root: ctx_project_root.clone(),
                        worktree_root: ctx_worktree_root.clone(),
                        branch: ctx_branch.clone(),
                        is_active_project: true,
                        project_id: Some(ctx_project_id.clone()),
                        worktree_id: Some(ctx_worktree_id.clone()),
                        position: event.position,
                    });
                    cx.notify();
                }),
            );

        if is_main_base {
            row = row.child(render_sidebar_branch_icon(if is_active {
                p.text_primary
            } else {
                p.text_muted
            }));
        } else {
            row = row.child(div().flex_none().w(px(6.0)).h(px(6.0)).rounded(px(3.0)).bg(
                if terminal_attention > 0 {
                    attention_amber
                } else {
                    accent_color
                },
            ));
        }

        row = row.child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(11.5))
                .font_weight(if is_active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if is_active {
                    p.text_primary
                } else {
                    p.text_secondary
                })
                .child(item.branch.clone()),
        );

        if is_main_base {
            row = row.child(
                div()
                    .flex_none()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(p.hover)
                    .text_size(px(9.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_muted)
                    .child(if is_active { "BASE ▾" } else { "BASE" }),
            );
        }

        if terminal_attention > 0 {
            row = row.child(
                div()
                    .flex_none()
                    .px(px(5.0))
                    .h(px(16.0))
                    .rounded(px(8.0))
                    .bg(attention_amber)
                    .flex()
                    .items_center()
                    .text_size(px(9.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb_hex(0x0E_10_14))
                    .child(terminal_attention.to_string()),
            );
        } else if item.changed_count > 0 {
            row = row.child(
                div()
                    .flex_none()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(p.hover)
                    .font_family("JetBrains Mono")
                    .text_size(px(10.0))
                    .text_color(p.text_muted)
                    .child(item.changed_count.to_string()),
            );
        }
        row
    }

    fn render_sidebar_inactive_worktree_row(
        &self,
        project_idx: usize,
        wt_idx: usize,
        project_root: &Path,
        wt: &SidebarWorktreeEntry,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<KovaTheme>();
        let accent_color = hsla_from_rgba(wt.accent.color(theme.worktree()));
        let attention_amber = hsla_from_rgba(theme.status().blocked_staging);
        let terminal_attention = self.worktree_attention_count(&wt.root_path, cx);
        let project_root_owned = project_root.to_path_buf();
        let wt_root_owned = wt.root_path.clone();
        let ctx_project_root = project_root.to_path_buf();
        let ctx_wt_root = wt.root_path.clone();
        let ctx_branch = wt.branch.clone();
        let is_main_base = wt.is_main_base;

        let mut row = div()
            .id(("sidebar-inactive-wt", project_idx * 1000 + wt_idx))
            .w_full()
            .h(px(28.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .hover(move |s| s.bg(p.hover))
            .flex()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.pending_worktree_switch = Some(wt_root_owned.clone());
                    this.project_rail.expand_project(&project_root_owned);
                    this.switch_project_from_rail(project_root_owned.clone(), window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if is_main_base {
                        return;
                    }
                    cx.stop_propagation();
                    this.finish_menu.close();
                    this.worktree_bar.close_item_menu();
                    this.worktree_bar.close_overflow_menu();
                    this.project_rail_context_menu = None;
                    this.sidebar_worktree_menu_bounds.set(None);
                    this.sidebar_worktree_context_menu = Some(SidebarWorktreeContextMenu {
                        project_root: ctx_project_root.clone(),
                        worktree_root: ctx_wt_root.clone(),
                        branch: ctx_branch.clone(),
                        is_active_project: false,
                        project_id: None,
                        worktree_id: None,
                        position: event.position,
                    });
                    cx.notify();
                }),
            );

        if is_main_base {
            row = row.child(render_sidebar_branch_icon(p.text_muted));
        } else {
            row = row.child(div().flex_none().w(px(6.0)).h(px(6.0)).rounded(px(3.0)).bg(
                if terminal_attention > 0 {
                    attention_amber
                } else {
                    accent_color
                },
            ));
        }

        row = row.child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(11.0))
                .text_color(p.text_muted)
                .child(wt.branch.clone()),
        );

        if terminal_attention > 0 {
            row = row.child(
                div()
                    .flex_none()
                    .px(px(4.0))
                    .h(px(14.0))
                    .rounded(px(7.0))
                    .bg(attention_amber)
                    .flex()
                    .items_center()
                    .text_size(px(8.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(hsla_from_rgba(theme.text().inverse))
                    .child(terminal_attention.to_string()),
            );
        }
        row
    }

    /// Closes open terminals for a linked worktree and removes/prunes it from Git and disk.
    pub(super) fn close_and_clean_sidebar_worktree(
        &mut self,
        menu: &SidebarWorktreeContextMenu,
        cx: &mut Context<'_, Self>,
    ) {
        self.worktree_terminals.remove(&menu.worktree_root);
        self.worktree_terminal_owners.remove(&menu.worktree_root);

        if menu.is_active_project
            && let (Some(project_id), Some(worktree_id)) =
                (menu.project_id.clone(), menu.worktree_id.clone())
        {
            self.emit_worktree_command(WorktreeHostCommand::ExecuteFinish {
                project_id,
                worktree_id,
                kind: FinishActionKind::CleanupWorktree,
                confirm_dirty: true,
            });
            self.set_notice(
                StatusKind::Info,
                format!("Closing & cleaning worktree '{}'…", menu.branch),
                cx,
            );
            cx.notify();
            return;
        }

        let project_root = menu.project_root.clone();
        let worktree_root = menu.worktree_root.clone();
        let branch = menu.branch.clone();
        // Optimistically remove from the sidebar cache immediately for zero-latency feedback.
        if let Some(list) = self.sidebar_worktrees_cache.get_mut(&project_root) {
            list.retain(|entry| entry.root_path != worktree_root);
        }
        self.set_notice(
            StatusKind::Info,
            format!("Closing & cleaning worktree '{branch}'…"),
            cx,
        );
        cx.notify();
        let bg = cx.background_executor().clone();
        let proj_for_bg = project_root.clone();
        let wt_for_bg = worktree_root.clone();
        let task = bg.spawn(async move {
            kova_tools::git::fast_remove_worktree_dirs(&proj_for_bg, &[wt_for_bg])
                .map(|_| ())
                .map_err(|err| err.to_string())
        });
        cx.spawn(async move |this, cx| {
            let res = task.await;
            drop(this.update(cx, |shell, cx| {
                match res {
                    Ok(()) => {
                        shell.set_notice(
                            StatusKind::Info,
                            format!("Closed & cleaned worktree '{branch}'"),
                            cx,
                        );
                    }
                    Err(err) => {
                        shell.set_notice(
                            StatusKind::Error,
                            format!("Failed to clean worktree '{branch}': {err}"),
                            cx,
                        );
                    }
                }
                cx.notify();
            }));
        })
        .detach();
    }

    /// Renders the floating right-click context menu for a linked worktree in the left sidebar.
    #[allow(
        clippy::too_many_lines,
        reason = "renders Switch, Copy Path, Finish, and Close & Clean Worktree items in one popover"
    )]
    pub(super) fn render_sidebar_worktree_context_menu_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<AnyElement> {
        let menu = self.sidebar_worktree_context_menu.clone()?;
        let bounds_cell = self.sidebar_worktree_menu_bounds.clone();
        let left = f32::from(menu.position.x).max(8.0);
        let top = f32::from(menu.position.y).max(8.0);

        let switch_menu = menu.clone();
        let copy_path = menu.worktree_root.display().to_string();
        let finish_ids = menu
            .is_active_project
            .then(|| menu.project_id.clone().zip(menu.worktree_id.clone()))
            .flatten();
        let clean_menu = menu.clone();

        let item = |id: &'static str, label: &'static str, danger: bool| {
            div()
                .id(id)
                .w_full()
                .h(px(26.0))
                .px(px(10.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .text_size(px(12.0))
                .text_color(if danger { p.error } else { p.text_primary })
                .cursor_pointer()
                .hover(move |s| s.bg(p.hover))
                .child(label)
        };

        let elevated = hsla_from_rgba(cx.global::<KovaTheme>().surfaces().elevated);
        let mut popup = div()
            .id("sidebar-worktree-context-menu")
            .absolute()
            .left(px(left))
            .top(px(top))
            .min_w(px(196.0))
            .p(px(5.0))
            .rounded(px(10.0))
            .bg(elevated)
            .border_1()
            .border_color(p.border_strong())
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                gpui::canvas(
                    move |bounds, _window, _cx| bounds_cell.set(Some(bounds)),
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(
                item("sidebar-wt-ctx-switch", "Switch to Worktree", false).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        this.sidebar_worktree_context_menu = None;
                        this.sidebar_worktree_menu_bounds.set(None);
                        if switch_menu.is_active_project
                            && let (Some(pid), Some(wid)) = (
                                switch_menu.project_id.clone(),
                                switch_menu.worktree_id.clone(),
                            )
                        {
                            this.emit_worktree_command(WorktreeHostCommand::SelectWorktree {
                                project_id: pid,
                                worktree_id: wid,
                            });
                        } else {
                            this.pending_worktree_switch = Some(switch_menu.worktree_root.clone());
                            this.project_rail.expand_project(&switch_menu.project_root);
                            this.switch_project_from_rail(
                                switch_menu.project_root.clone(),
                                window,
                                cx,
                            );
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }),
                ),
            )
            .child(
                item("sidebar-wt-ctx-copy", "Copy Path", false).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.sidebar_worktree_context_menu = None;
                        this.sidebar_worktree_menu_bounds.set(None);
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_path.clone()));
                        this.set_notice(StatusKind::Info, format!("Copied {copy_path}"), cx);
                        cx.stop_propagation();
                        cx.notify();
                    }),
                ),
            );

        if let Some((pid, wid)) = finish_ids {
            popup = popup.child(
                item("sidebar-wt-ctx-finish", "Finish…", false).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.sidebar_worktree_context_menu = None;
                        this.sidebar_worktree_menu_bounds.set(None);
                        this.emit_worktree_command(WorktreeHostCommand::SelectWorktree {
                            project_id: pid.clone(),
                            worktree_id: wid.clone(),
                        });
                        this.toggle_finish_menu(cx);
                        cx.stop_propagation();
                        cx.notify();
                    }),
                ),
            );
        }

        popup = popup
            .child(div().h(px(1.0)).my(px(2.0)).bg(p.border_subtle))
            .child(
                item("sidebar-wt-ctx-clean", "Close & Clean Worktree", true).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.sidebar_worktree_context_menu = None;
                        this.sidebar_worktree_menu_bounds.set(None);
                        this.close_and_clean_sidebar_worktree(&clean_menu, cx);
                        cx.stop_propagation();
                    }),
                ),
            );

        Some(popup.into_any_element())
    }
}

fn render_sidebar_chevron_icon(expanded: bool, color: gpui::Hsla) -> AnyElement {
    crate::dock::project_icons::vector_icon(10.0, 10.0, move |ox, oy, window| {
        let pts: &[(f32, f32)] = if expanded {
            &[(2.2, 3.6), (5.0, 6.6), (7.8, 3.6)]
        } else {
            &[(3.6, 2.2), (6.6, 5.0), (3.6, 7.8)]
        };
        crate::dock::project_icons::stroke_segments(window, 1.3, color, &[pts], ox, oy);
    })
}

fn render_sidebar_collapse_icon(color: gpui::Hsla) -> AnyElement {
    crate::dock::project_icons::vector_icon(12.0, 12.0, move |ox, oy, window| {
        crate::dock::project_icons::stroke_segments(
            window,
            1.3,
            color,
            &[
                &[(6.0, 3.0), (3.2, 6.0), (6.0, 9.0)],
                &[(9.2, 3.0), (6.4, 6.0), (9.2, 9.0)],
            ],
            ox,
            oy,
        );
    })
}

fn render_sidebar_branch_icon(color: gpui::Hsla) -> AnyElement {
    crate::dock::project_icons::vector_icon(12.0, 12.0, move |ox, oy, window| {
        crate::dock::project_icons::stroke_segments(
            window,
            1.25,
            color,
            &[
                &[(3.5, 2.2), (3.5, 9.8)],
                &[(8.5, 3.2), (8.5, 5.8), (3.5, 8.0)],
            ],
            ox,
            oy,
        );
    })
}

/// Renders a sleek 22×22 soft-tinted vector stack icon for each project in the expanded sidebar.
pub(super) fn render_sidebar_stack_icon(
    stack: BuildSystemKind,
    project_name: &str,
    theme: &KovaTheme,
) -> Div {
    let color = match stack {
        BuildSystemKind::Gradle | BuildSystemKind::Maven | BuildSystemKind::Mixed => {
            rgb_hex(0xF8_98_20)
        }
        BuildSystemKind::React => hsla_from_rgba(RgbaColor::rgb(0x61, 0xDA, 0xFB)),
        BuildSystemKind::Node => hsla_from_rgba(theme.status().ready_running_connected_add),
        BuildSystemKind::Flutter | BuildSystemKind::Dart => hsla_from_rgba(theme.worktree().wt4),
        BuildSystemKind::Cargo => rgb_hex(0xDE_A5_84),
        BuildSystemKind::Unknown => crate::dock::project_rail::neutral_project_accent(project_name),
    };
    let glyph = crate::dock::project_icons::vector_icon(13.0, 13.0, move |ox, oy, window| {
        let segs: &[&[(f32, f32)]] = match stack {
            // Coffee cup / JVM glyph
            BuildSystemKind::Gradle | BuildSystemKind::Maven | BuildSystemKind::Mixed => &[
                &[
                    (2.6, 5.0),
                    (8.8, 5.0),
                    (8.8, 9.2),
                    (7.4, 10.8),
                    (4.0, 10.8),
                    (2.6, 9.2),
                    (2.6, 5.0),
                ],
                &[(8.8, 6.0), (10.8, 6.0), (10.8, 8.2), (8.8, 8.2)],
                &[(4.8, 2.2), (4.8, 3.6)],
                &[(6.8, 2.0), (6.8, 3.6)],
            ],
            // Angle brackets </> for React / TS
            BuildSystemKind::React => &[
                &[(4.2, 3.5), (1.8, 6.5), (4.2, 9.5)],
                &[(8.8, 3.5), (11.2, 6.5), (8.8, 9.5)],
                &[(7.4, 2.8), (5.6, 10.2)],
            ],
            // Hexagon for Node / JS
            BuildSystemKind::Node => &[&[
                (6.5, 1.8),
                (10.6, 4.1),
                (10.6, 8.9),
                (6.5, 11.2),
                (2.4, 8.9),
                (2.4, 4.1),
                (6.5, 1.8),
            ]],
            // Flutter wing chevrons
            BuildSystemKind::Flutter | BuildSystemKind::Dart => &[
                &[(7.6, 2.0), (3.0, 6.6), (5.0, 8.6)],
                &[(10.0, 5.2), (5.4, 9.8), (9.2, 11.2)],
            ],
            // Rust / Cargo crate diamond
            BuildSystemKind::Cargo => &[
                &[(6.5, 2.0), (11.0, 4.5), (6.5, 7.0), (2.0, 4.5), (6.5, 2.0)],
                &[
                    (2.0, 4.5),
                    (2.0, 8.7),
                    (6.5, 11.2),
                    (11.0, 8.7),
                    (11.0, 4.5),
                ],
                &[(6.5, 7.0), (6.5, 11.2)],
            ],
            // Crisp folder glyph for generic projects
            BuildSystemKind::Unknown => &[&[
                (2.0, 3.6),
                (5.2, 3.6),
                (6.4, 5.0),
                (11.0, 5.0),
                (11.0, 10.0),
                (2.0, 10.0),
                (2.0, 3.6),
            ]],
        };
        crate::dock::project_icons::stroke_segments(window, 1.3, color, segs, ox, oy);
    });
    div()
        .w(px(22.0))
        .h(px(22.0))
        .flex_none()
        .rounded(px(6.0))
        .bg(color.opacity(0.15))
        .flex()
        .items_center()
        .justify_center()
        .child(glyph)
}
