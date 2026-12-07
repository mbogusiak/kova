//! 48 px Project Rail model, 28 px SVG-style vector project tiles, tooltips,
//! and mutually exclusive left-panel mode island (`KOVA-096`).
//!
//! All state models in this module are pure headless Rust structures that can
//! be unit-tested without a GPUI window or GPU context.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, Context, FontWeight, Hsla, IntoElement, ParentElement, PathBuilder, Render, Styled,
    Window, div, px,
};
use kova_core::{BuildSystemKind, RecentProject};

use crate::dock::layout::DockToolId;
use crate::dock::project_icons::{
    paint_outlined_rounded_rect, paint_rounded_rect, pt, stroke_segments, vector_icon,
};
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Fixed width of the vertical Project Rail on the far left of the workspace.
pub const PROJECT_RAIL_WIDTH_PX: f32 = 48.0;

/// Fixed square size of each vector project tile inside the Project Rail.
pub const PROJECT_TILE_SIZE_PX: f32 = 28.0;

/// Diameter of the project health status badge dot anchored to each tile.
pub const PROJECT_BADGE_SIZE_PX: f32 = 7.0;

/// Mutually exclusive mode of the single 256 px left panel (`KOVA-096`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeftPanelMode {
    /// Project file tree (`Files`, `⌘1` / `Alt+1`).
    Files,
    /// Git commit / changes panel (`Git`, `⌘9` / `Alt+9`).
    Git,
    /// Database & Schema Explorer (`DB`, `⌘6` / `Alt+6`).
    Database,
}

impl LeftPanelMode {
    /// Canonical ordered list of the three mutually exclusive left-panel modes.
    pub const ALL: [Self; 3] = [Self::Files, Self::Git, Self::Database];

    /// Maps this mode to its underlying [`DockToolId`].
    #[must_use]
    pub const fn tool(self) -> DockToolId {
        match self {
            Self::Files => DockToolId::Project,
            Self::Git => DockToolId::Commit,
            Self::Database => DockToolId::Database,
        }
    }

    /// Maps a [`DockToolId`] back to a [`LeftPanelMode`] if it belongs to the left panel.
    #[must_use]
    pub const fn from_tool(tool: DockToolId) -> Option<Self> {
        match tool {
            DockToolId::Project => Some(Self::Files),
            DockToolId::Commit => Some(Self::Git),
            DockToolId::Database => Some(Self::Database),
            _ => None,
        }
    }

    /// Short label displayed in the Project Rail bottom mode island.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Git => "Git",
            Self::Database => "DB",
        }
    }

    /// Platform-native shortcut label shown alongside the mode button and tooltip.
    #[must_use]
    pub const fn display_shortcut(self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            match self {
                Self::Files => "⌘1",
                Self::Git => "⌘9",
                Self::Database => "⌘6",
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            match self {
                Self::Files => "Alt+1",
                Self::Git => "Alt+9",
                Self::Database => "Alt+6",
            }
        }
    }

    /// Tooltip string combining the mode label and platform shortcut (e.g. `"DB (⌘6)"`).
    #[must_use]
    pub fn tooltip_label(self) -> String {
        format!("{} ({})", self.label(), self.display_shortcut())
    }
}

/// Health / lifecycle status displayed as a badge dot on a project tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjectHealthStatus {
    /// Project is loaded and ready.
    Active,
    /// Project has an active build, run, or test process.
    Running,
    /// Project has background indexing or working activity.
    Working,
    /// Project is blocked awaiting user input or review.
    Blocked,
    /// Project has build or runtime errors.
    Error,
    /// Project is hibernated to conserve memory.
    Hibernated,
}

impl ProjectHealthStatus {
    /// Human-readable status label for tooltips.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Running => "Running",
            Self::Working => "Working",
            Self::Blocked => "Blocked",
            Self::Error => "Error",
            Self::Hibernated => "Hibernated",
        }
    }

    /// Resolves the badge color from [`KovaTheme::status`] (or muted text when hibernated).
    #[must_use]
    pub fn badge_color(self, theme: &KovaTheme) -> Hsla {
        let status = theme.status();
        match self {
            Self::Active | Self::Running => hsla_from_rgba(status.ready_running_connected_add),
            Self::Working => hsla_from_rgba(status.working_modified_active_tool),
            Self::Blocked => hsla_from_rgba(status.blocked_staging),
            Self::Error => hsla_from_rgba(status.error_breakpoint_destruction_prod),
            Self::Hibernated => hsla_from_rgba(theme.text().muted),
        }
    }
}

/// Headless metadata for one project tile in the 48 px Project Rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRailEntry {
    /// Stable identifier for GPUI element IDs and selection.
    pub id: String,
    /// Display name of the project (typically directory name).
    pub name: String,
    /// Root filesystem path of the project.
    pub root: PathBuf,
    /// Detected build system / stack (`Maven`, `Gradle`, `Cargo`, etc.).
    pub stack: BuildSystemKind,
    /// Active worktree or branch name.
    pub active_worktree: String,
    /// Total number of worktrees attached to this project.
    pub worktree_count: usize,
    /// Estimated resident memory usage in MiB, when known.
    pub ram_mb: Option<u32>,
    /// Whether the project is currently hibernated.
    pub hibernated: bool,
    /// Status badge state.
    pub status: ProjectHealthStatus,
    /// Whether this project is currently active in the workspace.
    pub is_active: bool,
}

impl ProjectRailEntry {
    /// Builds a two-character uppercase monogram from the project name.
    #[must_use]
    pub fn monogram(&self) -> String {
        let mut chars = self.name.chars().filter(char::is_ascii_alphanumeric);
        let first = chars.next().map_or('P', |c| c.to_ascii_uppercase());
        let second = chars.next().map(|c| c.to_ascii_uppercase());
        match second {
            Some(ch) => format!("{first}{ch}"),
            None => first.to_string(),
        }
    }

    /// Human-readable stack label for the tooltip.
    #[must_use]
    pub const fn stack_label(&self) -> &'static str {
        match self.stack {
            BuildSystemKind::Gradle => "Gradle",
            BuildSystemKind::Maven => "Maven",
            BuildSystemKind::Cargo => "Cargo",
            BuildSystemKind::Flutter => "Flutter",
            BuildSystemKind::Dart => "Dart",
            BuildSystemKind::Mixed => "Maven + Gradle",
            BuildSystemKind::Unknown => "Workspace",
        }
    }

    /// Formats the tooltip metadata lines for this project entry.
    #[must_use]
    pub fn tooltip_summary(&self) -> ProjectRailTooltipSummary {
        let worktree = if self.worktree_count > 1 {
            format!(
                "{} ({} worktrees)",
                self.active_worktree, self.worktree_count
            )
        } else {
            self.active_worktree.clone()
        };
        let ram = self
            .ram_mb
            .map_or_else(|| "—".to_owned(), |mb| format!("{mb} MB"));
        let hibernation = if self.hibernated {
            "Hibernated".to_owned()
        } else {
            format!("Awake ({})", self.status.label())
        };
        ProjectRailTooltipSummary {
            title: self.name.clone(),
            stack: self.stack_label().to_owned(),
            worktree,
            ram,
            hibernation,
        }
    }
}

/// Structured headless tooltip content for a [`ProjectRailEntry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRailTooltipSummary {
    /// Project name heading.
    pub title: String,
    /// Stack / build system label.
    pub stack: String,
    /// Active worktree (and count when > 1).
    pub worktree: String,
    /// Formatted RAM usage string.
    pub ram: String,
    /// Hibernation / lifecycle state.
    pub hibernation: String,
}

/// Headless state model for the 48 px Project Rail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectRailModel {
    /// Ordered project tiles shown in the upper rail section.
    pub entries: Vec<ProjectRailEntry>,
    /// Index of the currently hovered project tile, if any.
    pub hovered_project: Option<usize>,
    /// Currently hovered left-panel mode button in the bottom island, if any.
    pub hovered_mode: Option<LeftPanelMode>,
}

impl ProjectRailModel {
    /// Returns the fixed ordered bottom-island modes (`Files`, `Git`, `DB`).
    #[must_use]
    pub const fn bottom_modes() -> &'static [LeftPanelMode; 3] {
        &LeftPanelMode::ALL
    }

    /// Returns the currently active project entry, if any.
    #[must_use]
    pub fn active_entry(&self) -> Option<&ProjectRailEntry> {
        self.entries.iter().find(|entry| entry.is_active)
    }

    /// Returns the number of projects currently hibernated in the rail (`KOVA-112`).
    #[must_use]
    pub fn sleeping_project_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.hibernated).count()
    }

    /// Applies live hibernation state, RAM accounting (MiB), and health status for `root`.
    ///
    /// Returns `true` when a matching rail entry was updated.
    pub fn apply_project_lifecycle(
        &mut self,
        root: &Path,
        hibernated: bool,
        ram_mb: Option<u32>,
        status: ProjectHealthStatus,
    ) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.root == root) else {
            return false;
        };
        entry.hibernated = hibernated;
        entry.ram_mb = ram_mb;
        entry.status = status;
        true
    }

    /// Synchronizes rail entries from the active workspace root, active branch/worktree,
    /// recent projects list, and whether any run/build process is currently active.
    pub fn sync_projects(
        &mut self,
        active_root: Option<&Path>,
        active_branch: Option<&str>,
        recent: &[RecentProject],
        is_running: bool,
    ) {
        let mut entries = Vec::new();
        let active_wt = active_branch
            .filter(|b| !b.is_empty())
            .unwrap_or("main")
            .to_owned();

        if let Some(root) = active_root {
            let name = root.file_name().map_or_else(
                || "Workspace".to_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            let stack = BuildSystemKind::detect(root);
            entries.push(ProjectRailEntry {
                id: format!("rail-project-{}", root.display()),
                name,
                root: root.to_path_buf(),
                stack,
                active_worktree: active_wt,
                worktree_count: 1,
                ram_mb: None,
                hibernated: false,
                status: if is_running {
                    ProjectHealthStatus::Running
                } else {
                    ProjectHealthStatus::Active
                },
                is_active: true,
            });
        }

        for project in recent {
            if active_root.is_some_and(|root| root == project.root.as_path()) {
                continue;
            }
            let stack = if project.root.is_dir() {
                BuildSystemKind::detect(&project.root)
            } else {
                BuildSystemKind::Unknown
            };
            entries.push(ProjectRailEntry {
                id: format!("rail-project-{}", project.root.display()),
                name: project.name.clone(),
                root: project.root.clone(),
                stack,
                active_worktree: "main".to_owned(),
                worktree_count: 1,
                ram_mb: None,
                hibernated: true,
                status: ProjectHealthStatus::Hibernated,
                is_active: false,
            });
        }

        self.entries = entries;
        if let Some(idx) = self.hovered_project
            && idx >= self.entries.len()
        {
            self.hovered_project = None;
        }
    }
}

/// GPUI tooltip view for a [`ProjectRailEntry`], displaying stack, worktree, RAM, and hibernation.
#[derive(Debug, Clone)]
pub struct ProjectRailTooltip {
    /// Formatted tooltip summary lines.
    pub summary: ProjectRailTooltipSummary,
    /// Status badge dot color.
    pub badge_color: Hsla,
    /// Tooltip background color.
    pub bg: Hsla,
    /// Tooltip border color.
    pub border: Hsla,
    /// Primary text color.
    pub text_primary: Hsla,
    /// Secondary text color.
    pub text_secondary: Hsla,
    /// Muted text color.
    pub text_muted: Hsla,
}

impl ProjectRailTooltip {
    /// Builds a themed tooltip for `entry`.
    #[must_use]
    pub fn new(entry: &ProjectRailEntry, theme: &KovaTheme) -> Self {
        Self {
            summary: entry.tooltip_summary(),
            badge_color: entry.status.badge_color(theme),
            bg: hsla_from_rgba(theme.surfaces().elevated),
            border: hsla_from_rgba(theme.borders().strong),
            text_primary: hsla_from_rgba(theme.text().primary),
            text_secondary: hsla_from_rgba(theme.text().secondary),
            text_muted: hsla_from_rgba(theme.text().muted),
        }
    }
}

impl Render for ProjectRailTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<'_, Self>) -> impl IntoElement {
        let meta_row = |label: &'static str, value: &str, muted: Hsla, secondary: Hsla| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .text_size(px(10.0))
                .child(div().text_color(muted).child(label))
                .child(div().text_color(secondary).child(value.to_owned()))
        };

        div()
            .min_w(px(176.0))
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(6.0))
            .bg(self.bg)
            .border_1()
            .border_color(self.border)
            .flex()
            .flex_col()
            .gap(px(3.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .pb(px(2.0))
                    .child(div().size(px(7.0)).rounded(px(3.5)).bg(self.badge_color))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(self.text_primary)
                            .child(self.summary.title.clone()),
                    ),
            )
            .child(meta_row(
                "Stack",
                &self.summary.stack,
                self.text_muted,
                self.text_secondary,
            ))
            .child(meta_row(
                "Worktree",
                &self.summary.worktree,
                self.text_muted,
                self.text_secondary,
            ))
            .child(meta_row(
                "RAM",
                &self.summary.ram,
                self.text_muted,
                self.text_secondary,
            ))
            .child(meta_row(
                "State",
                &self.summary.hibernation,
                self.text_muted,
                self.text_secondary,
            ))
    }
}

/// Renders a crisp `28×28 px` vector SVG-style project tile with stack accent and status badge.
#[must_use]
pub fn render_project_tile(
    entry: &ProjectRailEntry,
    is_hovered: bool,
    theme: &KovaTheme,
) -> AnyElement {
    let badge_color = entry.status.badge_color(theme);
    let tile_bg = if entry.is_active {
        hsla_from_rgba(theme.surfaces().active)
    } else if is_hovered {
        hsla_from_rgba(theme.surfaces().hover)
    } else {
        hsla_from_rgba(theme.surfaces().elevated)
    };
    let border_color = if entry.is_active {
        hsla_from_rgba(theme.borders().focus)
    } else {
        hsla_from_rgba(theme.borders().subtle)
    };
    let fg_color = if entry.hibernated {
        hsla_from_rgba(theme.text().muted)
    } else if entry.is_active {
        hsla_from_rgba(theme.text().primary)
    } else {
        hsla_from_rgba(theme.text().secondary)
    };
    let stack = entry.stack;
    let monogram = entry.monogram();
    let island_bg = hsla_from_rgba(theme.surfaces().island);

    let tile_canvas = vector_icon(
        PROJECT_TILE_SIZE_PX,
        PROJECT_TILE_SIZE_PX,
        move |ox, oy, window| {
            paint_rounded_rect(window, (ox, oy), (0.5, 0.5, 27.0, 27.0), 6.0, tile_bg);
            paint_outlined_rounded_rect(
                window,
                (ox, oy),
                (0.5, 0.5, 27.0, 27.0),
                6.0,
                1.0,
                border_color,
            );
            paint_stack_corner_mark(ox, oy, window, stack, fg_color);
        },
    );

    div()
        .relative()
        .size(px(PROJECT_TILE_SIZE_PX))
        .flex()
        .items_center()
        .justify_center()
        .child(tile_canvas)
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg_color)
                .child(monogram),
        )
        .child(
            div()
                .absolute()
                .right(px(-1.0))
                .bottom(px(-1.0))
                .size(px(PROJECT_BADGE_SIZE_PX))
                .rounded(px(PROJECT_BADGE_SIZE_PX / 2.0))
                .bg(badge_color)
                .border_1()
                .border_color(island_bg),
        )
        .into_any_element()
}

/// Renders a crisp `14×14 px` plus vector icon for the `Add Project` button on the Project Rail.
#[must_use]
pub fn render_add_project_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        stroke_segments(
            window,
            1.4,
            color,
            &[&[(7.0, 2.5), (7.0, 11.5)], &[(2.5, 7.0), (11.5, 7.0)]],
            ox,
            oy,
        );
    })
}

fn paint_stack_corner_mark(
    ox: f32,
    oy: f32,
    window: &mut Window,
    stack: BuildSystemKind,
    color: Hsla,
) {
    let mut accent = color;
    accent.a *= 0.45;
    let mut builder = PathBuilder::stroke(px(1.1));
    match stack {
        BuildSystemKind::Maven | BuildSystemKind::Mixed => {
            builder.move_to(pt(ox, oy, 4.0, 6.0));
            builder.line_to(pt(ox, oy, 6.0, 4.0));
            builder.line_to(pt(ox, oy, 8.0, 6.0));
        }
        BuildSystemKind::Gradle => {
            builder.move_to(pt(ox, oy, 4.0, 5.0));
            builder.line_to(pt(ox, oy, 8.0, 5.0));
            builder.move_to(pt(ox, oy, 4.0, 7.0));
            builder.line_to(pt(ox, oy, 7.0, 7.0));
        }
        BuildSystemKind::Cargo => {
            builder.move_to(pt(ox, oy, 4.0, 4.0));
            builder.line_to(pt(ox, oy, 7.5, 4.0));
            builder.line_to(pt(ox, oy, 7.5, 7.5));
            builder.line_to(pt(ox, oy, 4.0, 7.5));
            builder.line_to(pt(ox, oy, 4.0, 4.0));
        }
        BuildSystemKind::Flutter | BuildSystemKind::Dart => {
            builder.move_to(pt(ox, oy, 4.0, 6.5));
            builder.line_to(pt(ox, oy, 7.0, 3.5));
        }
        BuildSystemKind::Unknown => return,
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, accent);
    }
}
