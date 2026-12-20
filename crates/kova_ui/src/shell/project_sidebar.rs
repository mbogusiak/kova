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
use kova_core::BuildSystemKind;
use kova_theme::RgbaColor;
use kova_tools::git::{GitRepository, WorktreeRole};

use super::worktree_bar::{WorktreeAccentSlot, WorktreeBarItem, WorktreeHostCommand};
use super::{Palette, ProjectRailContextMenu, WorkspaceShell, rgb_hex};
use crate::dock::{PROJECT_SIDEBAR_EXPANDED_WIDTH_PX, ProjectRailEntry, ProjectRailTooltip};
use crate::theme::{KovaTheme, hsla_from_rgba};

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
            .w(px(PROJECT_SIDEBAR_EXPANDED_WIDTH_PX))
            .h_full()
            .flex_none()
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
                    .px(px(6.0))
                    .py(px(4.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .children(project_sections),
            )
            .child(
                div()
                    .flex_none()
                    .w_full()
                    .px(px(6.0))
                    .py(px(6.0))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .child(horizontal_tool_stripe),
            )
    }

    fn render_sidebar_header(p: Palette, cx: &Context<'_, Self>) -> Div {
        div()
            .flex_none()
            .h(px(30.0))
            .w_full()
            .px(px(8.0))
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_muted)
                    .child("PROJECTS"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(
                        div()
                            .id("project-sidebar-add-project")
                            .w(px(22.0))
                            .h(px(22.0))
                            .rounded(px(4.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(14.0))
                            .text_color(p.text_muted)
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                            .on_click(cx.listener(|_this, _: &ClickEvent, window, cx| {
                                window.defer(cx, |window, cx| {
                                    window.dispatch_action(
                                        Box::new(crate::app_menu::OpenProject),
                                        cx,
                                    );
                                });
                            }))
                            .child("+"),
                    )
                    .child(
                        div()
                            .id("project-sidebar-collapse")
                            .w(px(22.0))
                            .h(px(22.0))
                            .rounded(px(4.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(12.0))
                            .text_color(p.text_muted)
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.project_rail.toggle_sidebar_collapsed();
                                cx.notify();
                            }))
                            .child("«"),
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
        let (stack_badge, stack_color) = sidebar_stack_badge(entry.stack, theme);
        let tooltip_entry = entry.clone();
        let root_for_chevron = entry.root.clone();
        let root_for_click = entry.root.clone();
        let root_for_ctx = entry.root.clone();

        let chevron = div()
            .id(("project-sidebar-chevron", idx))
            .w(px(16.0))
            .h(px(20.0))
            .flex_none()
            .rounded(px(3.0))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.0))
            .text_color(p.text_muted)
            .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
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
            .child(if is_expanded { "▾" } else { "▸" });

        let mut header_row = div()
            .id(("project-sidebar-row", idx))
            .relative()
            .w_full()
            .h(px(28.0))
            .px(px(4.0))
            .rounded(px(5.0))
            .bg(if is_active {
                p.active
            } else {
                hsla_from_rgba(theme.surfaces().canvas)
            })
            .hover(move |s| s.bg(p.hover))
            .flex()
            .items_center()
            .gap(px(5.0))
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
                        .top(px(5.0))
                        .w(px(2.0))
                        .h(px(18.0))
                        .rounded_r(px(1.0))
                        .bg(rgb_hex(0xFF_FF_FF)),
                )
            })
            .child(chevron)
            .child(
                div()
                    .flex_none()
                    .px(px(4.0))
                    .py(px(1.0))
                    .rounded(px(3.0))
                    .bg(rgb_hex(0x1A_1C_20))
                    .border_1()
                    .border_color(p.border_subtle)
                    .text_size(px(9.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(stack_color)
                    .child(stack_badge),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.0))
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
                    .px(px(4.0))
                    .h(px(15.0))
                    .rounded(px(7.0))
                    .bg(attention_amber)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(9.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb_hex(0x11_12_15))
                    .child(blocked_count.to_string()),
            );
        } else {
            header_row = header_row.child(
                div()
                    .flex_none()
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

    fn render_sidebar_worktree_children(
        &self,
        project_idx: usize,
        entry: &ProjectRailEntry,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let mut list = div()
            .w_full()
            .ml(px(11.0))
            .pl(px(7.0))
            .border_l_1()
            .border_color(p.border_subtle)
            .flex()
            .flex_col()
            .gap(px(2.0));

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
            list = list.child(
                div()
                    .id(("project-sidebar-add-wt", project_idx))
                    .w_full()
                    .h(px(22.0))
                    .px(px(6.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(11.0))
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
                    .child("+ Worktree"),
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
        list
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
            .h(px(24.0))
            .px(px(6.0))
            .rounded(px(4.0))
            .bg(p.active)
            .flex()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .hover(move |s| s.bg(p.hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.toggle_branches_popup(window, cx);
                }),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(p.text_primary)
                    .child("⌂"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_primary)
                    .child(branch.to_owned()),
            )
            .child(
                div()
                    .px(px(3.0))
                    .rounded(px(3.0))
                    .bg(p.island)
                    .text_size(px(8.0))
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
        let right_click_wt_id = item.worktree_id.clone();
        let is_main_base = item.is_main_base;

        let mut row = div()
            .id(("sidebar-active-wt", project_idx * 1000 + wt_idx))
            .w_full()
            .h(px(24.0))
            .px(px(6.0))
            .rounded(px(4.0))
            .bg(if is_active {
                p.active
            } else {
                hsla_from_rgba(theme.surfaces().canvas)
            })
            .when(is_active, |el| el.border_l_2().border_color(accent_color))
            .hover(move |s| s.bg(p.hover))
            .flex()
            .items_center()
            .gap(px(5.0))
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
                    this.worktree_bar.close_overflow_menu();
                    this.worktree_bar.toggle_item_menu_at(
                        right_click_wt_id.clone(),
                        f32::from(event.position.x),
                    );
                    cx.notify();
                }),
            );

        if is_main_base {
            row = row.child(
                div()
                    .flex_none()
                    .text_size(px(10.5))
                    .text_color(if is_active {
                        p.text_primary
                    } else {
                        p.text_muted
                    })
                    .child("⌂"),
            );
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
                    FontWeight::SEMIBOLD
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
                    .px(px(3.0))
                    .rounded(px(3.0))
                    .bg(p.island)
                    .text_size(px(8.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_muted)
                    .child(if is_active { "BASE ▾" } else { "BASE" }),
            );
        }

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
                    .text_color(rgb_hex(0x11_12_15))
                    .child(terminal_attention.to_string()),
            );
        } else if item.changed_count > 0 {
            row = row.child(
                div()
                    .flex_none()
                    .px(px(4.0))
                    .rounded(px(3.0))
                    .bg(p.island)
                    .text_size(px(9.5))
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
        let is_main_base = wt.is_main_base;

        let mut row = div()
            .id(("sidebar-inactive-wt", project_idx * 1000 + wt_idx))
            .w_full()
            .h(px(23.0))
            .px(px(6.0))
            .rounded(px(4.0))
            .hover(move |s| s.bg(p.hover))
            .flex()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.pending_worktree_switch = Some(wt_root_owned.clone());
                    this.project_rail.expand_project(&project_root_owned);
                    this.switch_project_from_rail(project_root_owned.clone(), window, cx);
                }),
            );

        if is_main_base {
            row = row.child(
                div()
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(p.text_muted)
                    .child("⌂"),
            );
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
                    .text_color(rgb_hex(0x11_12_15))
                    .child(terminal_attention.to_string()),
            );
        }
        row
    }
}

fn sidebar_stack_badge(stack: BuildSystemKind, theme: &KovaTheme) -> (&'static str, gpui::Hsla) {
    match stack {
        BuildSystemKind::Gradle | BuildSystemKind::Maven | BuildSystemKind::Mixed => {
            ("JVM", hsla_from_rgba(theme.status().blocked_staging))
        }
        BuildSystemKind::React => ("TS", hsla_from_rgba(RgbaColor::rgb(0x61, 0xDA, 0xFB))),
        BuildSystemKind::Node => (
            "JS",
            hsla_from_rgba(theme.status().ready_running_connected_add),
        ),
        BuildSystemKind::Flutter | BuildSystemKind::Dart => {
            ("FLT", hsla_from_rgba(theme.worktree().wt4))
        }
        BuildSystemKind::Cargo => ("RS", hsla_from_rgba(theme.worktree().wt1)),
        BuildSystemKind::Unknown => ("PRJ", hsla_from_rgba(theme.text().secondary)),
    }
}
