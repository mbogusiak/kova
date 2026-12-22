//! 48 px Project Rail model, 28 px SVG-style vector project tiles, tooltips,
//! and mutually exclusive left-panel mode island (`KOVA-096`).
//!
//! All state models in this module are pure headless Rust structures that can
//! be unit-tested without a GPUI window or GPU context.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, Context, FontWeight, Hsla, IntoElement, ParentElement, PathBuilder, Render, Styled,
    Window, div, px,
};
use kova_core::{BuildSystemKind, RecentProject};

use crate::dock::layout::DockToolId;
use crate::dock::project_icons::{pt, stroke_segments, vector_icon};
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Fixed width of the collapsed vertical Project Rail on the far left of the workspace.
pub const PROJECT_RAIL_WIDTH_PX: f32 = 64.0;

/// Width of the expanded Project & Worktree sidebar on the far left of the workspace.
pub const PROJECT_SIDEBAR_EXPANDED_WIDTH_PX: f32 = 248.0;

/// Fixed square size of each vector project tile inside the Project Rail.
pub const PROJECT_TILE_SIZE_PX: f32 = 38.0;

/// Diameter of the project health status badge dot anchored to each tile.
pub const PROJECT_BADGE_SIZE_PX: f32 = 8.0;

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
    /// Distinct stack labels discovered across monorepo modules (e.g. `["JVM", "React", "Flutter"]`) (`KOVA-141`).
    pub module_stacks: Vec<String>,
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
            BuildSystemKind::React => "React",
            BuildSystemKind::Node => "Node.js",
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
        let stack = if self.module_stacks.len() >= 2 {
            self.module_stacks.join(" · ")
        } else {
            self.stack_label().to_owned()
        };
        ProjectRailTooltipSummary {
            title: self.name.clone(),
            stack,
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

/// Headless state model for the expandable Project & Worktree sidebar (collapses to 48 px rail).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectRailModel {
    /// Ordered project tiles shown in the upper rail section.
    pub entries: Vec<ProjectRailEntry>,
    /// Index of the currently hovered project tile, if any.
    pub hovered_project: Option<usize>,
    /// Currently hovered left-panel mode button in the bottom island, if any.
    pub hovered_mode: Option<LeftPanelMode>,
    /// Currently hovered bottom-drawer tool button (`Run` / `Debug`) in the bottom island, if any.
    pub hovered_bottom_tool: Option<DockToolId>,
    /// When `true`, collapses the sidebar to the compact 48 px icon rail.
    pub sidebar_collapsed: bool,
    /// Project roots currently expanded to show their nested worktree list.
    pub expanded_projects: BTreeSet<PathBuf>,
    /// Project roots explicitly collapsed by the user (prevents auto-re-expanding on sync).
    pub manually_collapsed: BTreeSet<PathBuf>,
}

impl ProjectRailModel {
    /// Current sidebar width in logical pixels (`48.0` collapsed, `204.0` expanded).
    #[must_use]
    pub const fn sidebar_width_px(&self) -> f32 {
        if self.sidebar_collapsed {
            PROJECT_RAIL_WIDTH_PX
        } else {
            PROJECT_SIDEBAR_EXPANDED_WIDTH_PX
        }
    }

    /// Toggles between the expanded Project & Worktree sidebar and the 48 px icon rail.
    pub const fn toggle_sidebar_collapsed(&mut self) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
    }

    /// Returns `true` when the project at `root` is expanded to show its worktrees.
    #[must_use]
    pub fn is_project_expanded(&self, root: &Path) -> bool {
        self.expanded_projects.contains(root)
    }

    /// Toggles expanded/collapsed worktree visibility for `root`.
    pub fn toggle_project_expanded(&mut self, root: &Path) -> bool {
        if self.expanded_projects.remove(root) {
            self.manually_collapsed.insert(root.to_path_buf());
            false
        } else {
            self.manually_collapsed.remove(root);
            self.expanded_projects.insert(root.to_path_buf());
            true
        }
    }

    /// Ensures `root` is expanded in the sidebar.
    pub fn expand_project(&mut self, root: &Path) {
        self.manually_collapsed.remove(root);
        self.expanded_projects.insert(root.to_path_buf());
    }
    /// Returns the fixed ordered bottom-island modes (`Files`, `Git`, `DB`).
    #[must_use]
    pub const fn bottom_modes() -> &'static [LeftPanelMode; 3] {
        &LeftPanelMode::ALL
    }

    /// Returns the fixed ordered bottom-drawer tools (`Run`, `Debug`) in the 5-icon Tool Stripe.
    #[must_use]
    pub const fn bottom_drawer_tools() -> &'static [DockToolId; 2] {
        &[DockToolId::Run, DockToolId::Debug]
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

    /// Updates discovered monorepo stack labels for the project at `root` (`KOVA-141`).
    pub fn set_project_module_stacks(&mut self, root: &Path, stacks: Vec<String>) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.root == root) else {
            return false;
        };
        entry.module_stacks = stacks;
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
        let active_wt = active_branch
            .filter(|b| !b.is_empty())
            .unwrap_or("main")
            .to_owned();

        if let Some(root) = active_root
            && !self.manually_collapsed.contains(root)
        {
            self.expanded_projects.insert(root.to_path_buf());
        }

        // Build lookup for recent project names so existing slots keep stable order even when
        // `recent` arrives in MRU order or the active project changes.
        let mut recent_names: std::collections::HashMap<&Path, &str> =
            std::collections::HashMap::with_capacity(recent.len());
        for project in recent {
            recent_names
                .entry(project.root.as_path())
                .or_insert(project.name.as_str());
        }

        let mut ordered_roots: Vec<PathBuf> = Vec::with_capacity(recent.len() + 1);
        let mut seen: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::with_capacity(recent.len() + 1);

        // 1. Preserve existing rail order for every project still known (active or recent).
        for existing in &self.entries {
            let still_present = active_root.is_some_and(|r| r == existing.root.as_path())
                || recent_names.contains_key(existing.root.as_path());
            if still_present && seen.insert(existing.root.clone()) {
                ordered_roots.push(existing.root.clone());
            }
        }

        // 2. Append any newly opened active project if not already slotted.
        if let Some(root) = active_root {
            let owned = root.to_path_buf();
            if seen.insert(owned.clone()) {
                ordered_roots.push(owned);
            }
        }

        // 3. Append any newly discovered recent projects at the end.
        for project in recent {
            if seen.insert(project.root.clone()) {
                ordered_roots.push(project.root.clone());
            }
        }

        let mut entries = Vec::with_capacity(ordered_roots.len());
        for root in ordered_roots {
            let is_active = active_root.is_some_and(|active| active == root.as_path());
            let name = recent_names.get(root.as_path()).map_or_else(
                || {
                    root.file_name().map_or_else(
                        || "Workspace".to_owned(),
                        |n| n.to_string_lossy().into_owned(),
                    )
                },
                |n| (*n).to_owned(),
            );
            let stack = if root.is_dir() {
                BuildSystemKind::detect(&root)
            } else {
                BuildSystemKind::Unknown
            };
            let existing_module_stacks = self
                .entries
                .iter()
                .find(|entry| entry.root == root)
                .map(|entry| entry.module_stacks.clone())
                .unwrap_or_default();
            entries.push(ProjectRailEntry {
                id: format!("rail-project-{}", root.display()),
                name,
                root,
                stack,
                active_worktree: if is_active {
                    active_wt.clone()
                } else {
                    "main".to_owned()
                },
                worktree_count: 1,
                ram_mb: None,
                hibernated: !is_active,
                status: if is_active {
                    if is_running {
                        ProjectHealthStatus::Running
                    } else {
                        ProjectHealthStatus::Active
                    }
                } else {
                    ProjectHealthStatus::Hibernated
                },
                is_active,
                module_stacks: existing_module_stacks,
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

/// Visual tech-stack family used to color and draw each project tile icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectStackVisual {
    Jvm,
    ReactTs,
    NodeJs,
    FlutterDart,
    Rust,
    Neutral,
}

impl ProjectStackVisual {
    fn detect(entry: &ProjectRailEntry) -> Self {
        match entry.stack {
            BuildSystemKind::Maven | BuildSystemKind::Gradle | BuildSystemKind::Mixed => Self::Jvm,
            BuildSystemKind::React => Self::ReactTs,
            BuildSystemKind::Node => Self::NodeJs,
            BuildSystemKind::Flutter | BuildSystemKind::Dart => Self::FlutterDart,
            BuildSystemKind::Cargo => Self::Rust,
            BuildSystemKind::Unknown => Self::Neutral,
        }
    }

    fn brand_color(self, project_name: &str, theme: &KovaTheme) -> Hsla {
        match self {
            Self::Jvm => rgb_hex(0xF8_98_20),
            Self::ReactTs => rgb_hex(0x61_DA_FB),
            Self::NodeJs => hsla_from_rgba(theme.status().ready_running_connected_add),
            Self::FlutterDart => rgb_hex(0x42_A5_F5),
            Self::Rust => rgb_hex(0xDE_A5_84),
            Self::Neutral => neutral_project_accent(project_name),
        }
    }
}

/// Deterministic tasteful dark-UI accent color for projects without a specific stack brand icon.
#[must_use]
pub fn neutral_project_accent(name: &str) -> Hsla {
    const PALETTE: [u32; 6] = [
        0x60_A5_FA, // Sky
        0xA7_8B_FA, // Violet
        0x34_D3_99, // Emerald
        0xFB_71_85, // Rose
        0x2D_D4_BF, // Teal
        0xFB_BF_24, // Amber
    ];
    let hash = name.bytes().fold(0usize, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(usize::from(b))
    });
    rgb_hex(PALETTE[hash % PALETTE.len()])
}

fn rgb_hex(hex: u32) -> Hsla {
    let [_, r, g, b] = hex.to_be_bytes();
    gpui::Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: 1.0,
    }
    .into()
}

/// Renders a crisp `28×28 px` vector SVG-style project tile with stack icon and status badge.
#[must_use]
pub fn render_project_tile(
    entry: &ProjectRailEntry,
    is_hovered: bool,
    theme: &KovaTheme,
) -> AnyElement {
    render_project_tile_with_blocked(entry, is_hovered, 0, theme)
}

/// Renders a crisp `38×38 px` squircle project tile with a tech-stack brand icon (or accented
/// monogram) and top-right status badge (amber count pill when `blocked_count > 0`, blue dot for
/// working, green dot for ready).
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "renders the native SDF squircle tile, stack icon/monogram, and cutout status badge"
)]
pub fn render_project_tile_with_blocked(
    entry: &ProjectRailEntry,
    is_hovered: bool,
    blocked_count: usize,
    theme: &KovaTheme,
) -> AnyElement {
    let dock_bg = hsla_from_rgba(theme.surfaces().canvas);
    let visual_stack = ProjectStackVisual::detect(entry);
    let accent = visual_stack.brand_color(&entry.name, theme);
    let mut icon_color = accent;
    if entry.hibernated {
        icon_color.a *= 0.55;
    }
    let tile_bg = if entry.is_active {
        accent.opacity(0.16)
    } else if is_hovered {
        hsla_from_rgba(theme.surfaces().hover)
    } else {
        hsla_from_rgba(theme.surfaces().island)
    };
    let border_color = if entry.is_active {
        accent.opacity(0.55)
    } else if is_hovered {
        hsla_from_rgba(theme.borders().strong)
    } else {
        hsla_from_rgba(theme.borders().island)
    };
    let monogram = entry.monogram();

    let tile_canvas = vector_icon(
        PROJECT_TILE_SIZE_PX,
        PROJECT_TILE_SIZE_PX,
        move |ox, oy, window| {
            paint_stack_symbol(ox, oy, window, visual_stack, icon_color);
        },
    );

    let show_blocked_pill = blocked_count > 0 || entry.status == ProjectHealthStatus::Blocked;
    let status_badge: AnyElement = if show_blocked_pill {
        let count_text = blocked_count.max(1).to_string();
        div()
            .absolute()
            .right(px(-4.0))
            .top(px(-4.0))
            .p(px(1.5))
            .rounded_full()
            .bg(dock_bg)
            .child(
                div()
                    .min_w(px(14.0))
                    .h(px(14.0))
                    .px(px(3.5))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(hsla_from_rgba(theme.status().blocked_staging))
                    .text_size(px(9.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(dock_bg)
                    .child(count_text),
            )
            .into_any_element()
    } else {
        let badge_color = entry.status.badge_color(theme);
        div()
            .absolute()
            .right(px(-3.0))
            .top(px(-3.0))
            .size(px(PROJECT_BADGE_SIZE_PX + 4.0))
            .rounded_full()
            .bg(dock_bg)
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .size(px(PROJECT_BADGE_SIZE_PX))
                    .rounded_full()
                    .bg(badge_color),
            )
            .into_any_element()
    };

    let mut tile = div()
        .relative()
        .size(px(PROJECT_TILE_SIZE_PX))
        .rounded(px(10.0))
        .bg(tile_bg)
        .border_1()
        .border_color(border_color)
        .flex()
        .items_center()
        .justify_center()
        .child(tile_canvas);

    if visual_stack == ProjectStackVisual::Neutral {
        tile = tile.child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.5))
                .font_weight(FontWeight::BOLD)
                .text_color(icon_color)
                .child(monogram),
        );
    }

    tile.child(status_badge).into_any_element()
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

fn paint_stack_symbol(
    ox: f32,
    oy: f32,
    window: &mut Window,
    stack: ProjectStackVisual,
    color: Hsla,
) {
    // Scale 28px-authored geometry by 1.28x and center inside the 38px tile.
    let s = |x: f32, y: f32| {
        let cx = PROJECT_TILE_SIZE_PX * 0.5;
        pt(ox, oy, cx + (x - 14.0) * 1.28, cx + (y - 14.0) * 1.28)
    };
    let mut builder = PathBuilder::stroke(px(1.65));
    match stack {
        ProjectStackVisual::Jvm => {
            // Crisp Java coffee cup + steam strokes in #f89820.
            builder.move_to(s(9.0, 13.0));
            builder.line_to(s(9.0, 19.0));
            builder.line_to(s(17.5, 19.0));
            builder.line_to(s(17.5, 13.0));
            builder.line_to(s(9.0, 13.0));
            // Cup handle
            builder.move_to(s(17.5, 14.0));
            builder.line_to(s(20.0, 14.0));
            builder.line_to(s(20.0, 17.5));
            builder.line_to(s(17.5, 17.5));
            // Saucer
            builder.move_to(s(7.5, 21.0));
            builder.line_to(s(19.5, 21.0));
            // Steam lines
            builder.move_to(s(11.5, 10.5));
            builder.line_to(s(12.5, 7.5));
            builder.move_to(s(15.0, 10.5));
            builder.line_to(s(16.0, 7.5));
        }
        ProjectStackVisual::ReactTs => {
            // Crisp React-style atom diamond + nucleus in #61dafb.
            builder.move_to(s(14.0, 7.5));
            builder.line_to(s(20.5, 14.0));
            builder.line_to(s(14.0, 20.5));
            builder.line_to(s(7.5, 14.0));
            builder.line_to(s(14.0, 7.5));
            // Inner cross orbit
            builder.move_to(s(9.5, 9.5));
            builder.line_to(s(18.5, 18.5));
            builder.move_to(s(18.5, 9.5));
            builder.line_to(s(9.5, 18.5));
        }
        ProjectStackVisual::NodeJs => {
            // Crisp Node.js hexagon emblem in #3fb950.
            builder.move_to(s(14.0, 7.5));
            builder.line_to(s(20.0, 11.0));
            builder.line_to(s(20.0, 17.5));
            builder.line_to(s(14.0, 21.0));
            builder.line_to(s(8.0, 17.5));
            builder.line_to(s(8.0, 11.0));
            builder.line_to(s(14.0, 7.5));
            // Inner "N" stroke
            builder.move_to(s(11.5, 17.0));
            builder.line_to(s(11.5, 11.5));
            builder.line_to(s(16.5, 17.0));
            builder.line_to(s(16.5, 11.5));
        }
        ProjectStackVisual::FlutterDart => {
            // Crisp Flutter double chevron in #42a5f5.
            builder.move_to(s(16.5, 7.0));
            builder.line_to(s(9.5, 14.0));
            builder.line_to(s(12.5, 17.0));
            builder.move_to(s(18.5, 13.0));
            builder.line_to(s(13.0, 18.5));
            builder.line_to(s(16.5, 22.0));
        }
        ProjectStackVisual::Rust => {
            // Crisp Cargo crate / hexagonal emblem in #dea584.
            builder.move_to(s(14.0, 7.5));
            builder.line_to(s(20.0, 11.0));
            builder.line_to(s(20.0, 17.5));
            builder.line_to(s(14.0, 21.0));
            builder.line_to(s(8.0, 17.5));
            builder.line_to(s(8.0, 11.0));
            builder.line_to(s(14.0, 7.5));
            builder.move_to(s(8.0, 11.0));
            builder.line_to(s(14.0, 14.5));
            builder.line_to(s(20.0, 11.0));
            builder.move_to(s(14.0, 14.5));
            builder.line_to(s(14.0, 21.0));
        }
        ProjectStackVisual::Neutral => return,
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}
