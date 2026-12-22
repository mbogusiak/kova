//! Terminal tabs in the bottom dock: open (`Cmd+T`), close (`Cmd+W`, `×`, shell `exit`) and
//! rename (double-click a tab).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use gpui::{
    AppContext as _, ClickEvent, Context, Entity, EventEmitter, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use kova_config::KovaSettings;

use super::terminal_view::{TerminalLaunch, TerminalView, TerminalViewEvent};
use crate::dock::project_icons::{paint_rounded_rect, stroke_segments, vector_icon};
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Height of the single-row terminal tab strip and window controls in logical pixels (`KOVA-122`).
pub const TERMINAL_TAB_STRIP_HEIGHT_PX: f32 = 34.0;

/// Display mode of the right worktree terminal panel (`KOVA-122`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalPanelMode {
    /// Collapsed: hidden so the editor takes 100% width while PTY sessions remain alive in the
    /// background.
    Collapsed,
    /// Split: shown side-by-side with the editor and resizable via the right splitter.
    #[default]
    Split,
    /// Maximized: takes 100% of the workspace area beside any open left dock (hides the editor).
    Maximized,
}

impl TerminalPanelMode {
    /// Returns `true` when the terminal panel is visible (`Split` or `Maximized`).
    #[must_use]
    pub const fn is_open(self) -> bool {
        !matches!(self, Self::Collapsed)
    }

    /// Returns `true` when the terminal panel is maximized.
    #[must_use]
    pub const fn is_maximized(self) -> bool {
        matches!(self, Self::Maximized)
    }
}

/// Headless 3-state controller for the right worktree terminal panel (`KOVA-122`).
///
/// Remembers the last open mode (`Split` or `Maximized`) across `minimize()` / `toggle_open()`
/// transitions so collapsing and reopening restores the user's preferred layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPanelState {
    mode: TerminalPanelMode,
    last_open: TerminalPanelMode,
}

impl Default for TerminalPanelState {
    fn default() -> Self {
        Self::new(TerminalPanelMode::Split)
    }
}

impl TerminalPanelState {
    /// Creates a new state starting in `initial` mode.
    #[must_use]
    pub const fn new(initial: TerminalPanelMode) -> Self {
        let last_open = match initial {
            TerminalPanelMode::Collapsed | TerminalPanelMode::Split => TerminalPanelMode::Split,
            TerminalPanelMode::Maximized => TerminalPanelMode::Maximized,
        };
        Self {
            mode: initial,
            last_open,
        }
    }

    /// Current panel mode.
    #[must_use]
    pub const fn mode(self) -> TerminalPanelMode {
        self.mode
    }

    /// Last open mode (`Split` or `Maximized`) restored when reopening from `Collapsed`.
    #[must_use]
    pub const fn last_open_mode(self) -> TerminalPanelMode {
        self.last_open
    }

    /// Whether the panel is currently visible (`Split` or `Maximized`).
    #[must_use]
    pub const fn is_open(self) -> bool {
        self.mode.is_open()
    }

    /// Whether the panel is currently `Maximized`.
    #[must_use]
    pub const fn is_maximized(self) -> bool {
        self.mode.is_maximized()
    }

    /// Toggles between `Split` and `Maximized` (`Collapsed` transitions to `Maximized`).
    pub const fn toggle_maximize(&mut self) -> TerminalPanelMode {
        self.mode = match self.mode {
            TerminalPanelMode::Maximized => TerminalPanelMode::Split,
            TerminalPanelMode::Split | TerminalPanelMode::Collapsed => TerminalPanelMode::Maximized,
        };
        self.last_open = self.mode;
        self.mode
    }

    /// Collapses the panel while remembering the previous open mode (`Split` or `Maximized`).
    pub const fn minimize(&mut self) -> TerminalPanelMode {
        if self.mode.is_open() {
            self.last_open = self.mode;
        }
        self.mode = TerminalPanelMode::Collapsed;
        self.mode
    }

    /// Reopens to the last open mode when `Collapsed`, otherwise collapses while remembering the
    /// current mode.
    pub const fn toggle_open(&mut self) -> TerminalPanelMode {
        if self.mode.is_open() {
            self.minimize()
        } else {
            self.mode = self.last_open;
            self.mode
        }
    }

    /// Ensures the panel is open, restoring the last open mode if currently `Collapsed`.
    pub const fn open(&mut self) -> TerminalPanelMode {
        if !self.mode.is_open() {
            self.mode = self.last_open;
        }
        self.mode
    }

    /// Drops from `Maximized` back to `Split` when the user opens a file in the editor.
    ///
    /// Leaves `Split` and `Collapsed` unchanged and returns `true` only when a transition occurred.
    pub const fn unmaximize_for_editor(&mut self) -> bool {
        if matches!(self.mode, TerminalPanelMode::Maximized) {
            self.mode = TerminalPanelMode::Split;
            self.last_open = TerminalPanelMode::Split;
            true
        } else {
            false
        }
    }
}

/// Stable identifier of a terminal tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TerminalTabId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
struct TabEntry {
    id: TerminalTabId,
    ordinal: u64,
    custom_title: Option<String>,
}

/// Headless tab list of the terminal dock (order, active tab, titles).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalTabs {
    entries: Vec<TabEntry>,
    active: Option<TerminalTabId>,
    next_id: u64,
}

impl TerminalTabs {
    /// Appends a new tab and makes it active.
    pub fn add(&mut self) -> TerminalTabId {
        self.next_id += 1;
        let id = TerminalTabId(self.next_id);
        let ordinal = self.entries.iter().map(|e| e.ordinal).max().unwrap_or(0) + 1;
        self.entries.push(TabEntry {
            id,
            ordinal,
            custom_title: None,
        });
        self.active = Some(id);
        id
    }

    /// Removes `id`; activates its right neighbour (or the new last tab) if it was active.
    /// Returns whether the tab existed.
    pub fn close(&mut self, id: TerminalTabId) -> bool {
        let Some(index) = self.entries.iter().position(|e| e.id == id) else {
            return false;
        };
        self.entries.remove(index);
        if self.active == Some(id) {
            self.active = self
                .entries
                .get(index)
                .or_else(|| self.entries.last())
                .map(|e| e.id);
        }
        true
    }

    /// Activates `id` if it exists.
    pub fn select(&mut self, id: TerminalTabId) {
        if self.entries.iter().any(|e| e.id == id) {
            self.active = Some(id);
        }
    }

    /// Renames `id`; a blank name restores the default title.
    pub fn rename(&mut self, id: TerminalTabId, name: &str) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            let name = name.trim();
            entry.custom_title = (!name.is_empty()).then(|| name.to_owned());
        }
    }

    /// Title shown on the tab: the custom name, else `Local`, `Local (2)`, ….
    #[must_use]
    pub fn title(&self, id: TerminalTabId) -> Option<String> {
        self.entries.iter().find(|e| e.id == id).map(|e| {
            e.custom_title.clone().unwrap_or_else(|| {
                if e.ordinal == 1 {
                    "Local".to_owned()
                } else {
                    format!("Local ({})", e.ordinal)
                }
            })
        })
    }

    /// The active tab.
    #[must_use]
    pub const fn active(&self) -> Option<TerminalTabId> {
        self.active
    }

    /// Tab ids in display order.
    pub fn ids(&self) -> impl Iterator<Item = TerminalTabId> + '_ {
        self.entries.iter().map(|e| e.id)
    }

    /// Number of open tabs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no tab is open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Events emitted by the [`TerminalDock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalDockEvent {
    /// The last tab was closed; the workspace hides the terminal.
    AllClosed,
    /// User toggled maximize/restore via the header button (`⤢`/`⤡`) or tab-strip double-click.
    ToggleMaximize,
    /// User minimized/collapsed the terminal panel via the header button (`—`).
    Minimize,
    /// A terminal tab's agent attention indicator changed.
    AttentionChanged,
}

/// Headless per-worktree terminal session store keyed by physical worktree root (`KOVA-120`).
///
/// Mirrors `WorkspaceShell`'s `worktree_terminals` isolation contract without spawning child PTY
/// processes: each worktree root owns an independent [`TerminalLaunch`] (`cwd = Some(root)`) and
/// [`TerminalTabs`] list, preserved across worktree and project switches until removed or all tabs
/// are closed.
#[derive(Debug, Default)]
pub struct WorktreeTerminalSessions {
    entries: HashMap<PathBuf, (TerminalLaunch, TerminalTabs)>,
}

impl WorktreeTerminalSessions {
    /// Returns the terminal launch configuration and tab list for `worktree_root`, creating a new
    /// single-tab entry with `cwd = Some(worktree_root)` on first access.
    pub fn ensure(
        &mut self,
        worktree_root: &Path,
        settings: &KovaSettings,
    ) -> (&TerminalLaunch, &mut TerminalTabs) {
        let entry = self
            .entries
            .entry(worktree_root.to_path_buf())
            .or_insert_with(|| {
                let launch =
                    TerminalLaunch::from_settings(Some(worktree_root.to_path_buf()), settings);
                let mut tabs = TerminalTabs::default();
                tabs.add();
                (launch, tabs)
            });
        (&entry.0, &mut entry.1)
    }

    /// Returns the existing launch configuration and tab list for `worktree_root`, if any.
    #[must_use]
    pub fn get(&self, worktree_root: &Path) -> Option<(&TerminalLaunch, &TerminalTabs)> {
        self.entries
            .get(worktree_root)
            .map(|(launch, tabs)| (launch, tabs))
    }

    /// Closes tab `id` in `worktree_root`. If it was the last tab, removes the worktree's entry
    /// (mirroring [`TerminalDockEvent::AllClosed`]) and returns `true`.
    pub fn close_tab(&mut self, worktree_root: &Path, id: TerminalTabId) -> bool {
        let all_closed = self
            .entries
            .get_mut(worktree_root)
            .is_some_and(|(_, tabs)| tabs.close(id) && tabs.is_empty());
        if all_closed {
            self.entries.remove(worktree_root);
        }
        all_closed
    }

    /// Removes the terminal entry for a closed/deleted worktree without affecting other worktrees.
    pub fn remove(&mut self, worktree_root: &Path) -> bool {
        self.entries.remove(worktree_root).is_some()
    }

    /// Updates launch settings for every tracked worktree while preserving each worktree's `cwd`.
    pub fn update_settings(&mut self, settings: &KovaSettings) {
        for (root, (launch, _)) in &mut self.entries {
            *launch = TerminalLaunch::from_settings(Some(root.clone()), settings);
        }
    }

    /// Number of tracked worktree terminal docks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no worktree terminal docks are open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether a terminal dock exists for `worktree_root`.
    #[must_use]
    pub fn contains(&self, worktree_root: &Path) -> bool {
        self.entries.contains_key(worktree_root)
    }
}

/// Multi-tab terminal container shown in the right worktree panel or bottom dock.
pub struct TerminalDock {
    tabs: TerminalTabs,
    views: HashMap<TerminalTabId, (Entity<TerminalView>, Subscription)>,
    launch: TerminalLaunch,
    focus_handle: FocusHandle,
    renaming: Option<(TerminalTabId, String)>,
    context_menu: Option<TerminalTabId>,
    new_tab_menu_open: bool,
    is_maximized: bool,
}

impl std::fmt::Debug for TerminalDock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalDock")
            .field("tabs", &self.tabs)
            .field("renaming", &self.renaming)
            .field("is_maximized", &self.is_maximized)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<TerminalDockEvent> for TerminalDock {}

/// Maximum number of persisted terminal tabs restored per worktree (`KOVA-159`).
const MAX_PERSISTED_TERMINAL_TABS: usize = 8;

/// Persisted terminal tab layout for a single worktree (`KOVA-159`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedWorktreeTerminals {
    /// Tab titles in display order.
    pub titles: Vec<String>,
    /// Zero-based index of the active tab.
    pub active_index: usize,
}

fn default_terminal_tabs_state_path() -> PathBuf {
    let home = std::env::var_os("HOME").map_or_else(std::env::temp_dir, PathBuf::from);
    home.join(".cache").join("kova").join("terminal_tabs.tsv")
}

fn worktree_state_key(cwd: &Path) -> String {
    std::fs::canonicalize(cwd)
        .unwrap_or_else(|_| cwd.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn sanitize_field(value: &str) -> String {
    value.replace(['\t', '\r', '\n'], " ").trim().to_owned()
}

fn parse_persisted_map(text: &str) -> BTreeMap<String, PersistedWorktreeTerminals> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let mut parts = line.split('\t');
        let Some(key) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(active_idx) = parts.next().and_then(|s| s.parse::<usize>().ok()) else {
            continue;
        };
        let titles: Vec<String> = parts
            .take(MAX_PERSISTED_TERMINAL_TABS)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !titles.is_empty() {
            map.insert(
                key.to_owned(),
                PersistedWorktreeTerminals {
                    active_index: active_idx.min(titles.len().saturating_sub(1)),
                    titles,
                },
            );
        }
    }
    map
}

fn format_persisted_map(map: &BTreeMap<String, PersistedWorktreeTerminals>) -> String {
    let mut out = String::new();
    for (key, state) in map {
        if state.titles.is_empty() {
            continue;
        }
        let clean_key = sanitize_field(key);
        if clean_key.is_empty() {
            continue;
        }
        out.push_str(&clean_key);
        out.push('\t');
        out.push_str(&state.active_index.to_string());
        for title in state.titles.iter().take(MAX_PERSISTED_TERMINAL_TABS) {
            let clean = sanitize_field(title);
            out.push('\t');
            out.push_str(if clean.is_empty() { "Local" } else { &clean });
        }
        out.push('\n');
    }
    out
}

/// Loads persisted terminal tabs for `worktree_cwd` from `state_path` (`KOVA-159`).
#[must_use]
pub fn load_persisted_terminal_tabs_from(
    state_path: &Path,
    worktree_cwd: &Path,
) -> Option<PersistedWorktreeTerminals> {
    let text = std::fs::read_to_string(state_path).ok()?;
    let map = parse_persisted_map(&text);
    let key = worktree_state_key(worktree_cwd);
    map.get(&key).cloned()
}

/// Saves persisted terminal tabs for `worktree_cwd` into `state_path` (`KOVA-159`).
pub fn save_persisted_terminal_tabs_to(
    state_path: &Path,
    worktree_cwd: &Path,
    state: &PersistedWorktreeTerminals,
) {
    let mut map = std::fs::read_to_string(state_path)
        .ok()
        .map_or_else(BTreeMap::new, |text| parse_persisted_map(&text));
    let key = worktree_state_key(worktree_cwd);
    if state.titles.is_empty() {
        map.remove(&key);
    } else {
        map.insert(
            key,
            PersistedWorktreeTerminals {
                titles: state
                    .titles
                    .iter()
                    .take(MAX_PERSISTED_TERMINAL_TABS)
                    .cloned()
                    .collect(),
                active_index: state.active_index.min(state.titles.len().saturating_sub(1)),
            },
        );
    }
    if let Some(parent) = state_path.parent() {
        drop(std::fs::create_dir_all(parent));
    }
    drop(std::fs::write(state_path, format_persisted_map(&map)));
}

impl TerminalDock {
    /// Creates the dock, restoring persisted per-worktree tabs when available (`KOVA-159`), or
    /// starting one fresh session from `launch`.
    pub fn new(launch: TerminalLaunch, cx: &mut Context<'_, Self>) -> Self {
        let restored = launch.cwd.as_deref().and_then(|cwd| {
            load_persisted_terminal_tabs_from(&default_terminal_tabs_state_path(), cwd)
        });
        let mut dock = Self {
            tabs: TerminalTabs::default(),
            views: HashMap::new(),
            launch,
            focus_handle: cx.focus_handle(),
            renaming: None,
            context_menu: None,
            new_tab_menu_open: false,
            is_maximized: false,
        };
        if let Some(saved) = restored {
            let mut spawned_ids = Vec::with_capacity(saved.titles.len());
            for title in &saved.titles {
                let id = dock.spawn_tab(cx);
                if !title.trim().is_empty() {
                    dock.tabs.rename(id, title);
                }
                spawned_ids.push(id);
            }
            if let Some(&active_id) = spawned_ids.get(saved.active_index) {
                dock.tabs.select(active_id);
            }
        } else {
            dock.spawn_tab(cx);
            dock.persist_tabs();
        }
        dock
    }

    fn persist_tabs(&self) {
        let Some(cwd) = self.launch.cwd.as_deref() else {
            return;
        };
        let ids: Vec<TerminalTabId> = self.tabs.ids().collect();
        let titles: Vec<String> = ids
            .iter()
            .map(|&id| self.tabs.title(id).unwrap_or_else(|| "Local".to_owned()))
            .collect();
        let active_index = self
            .tabs
            .active()
            .and_then(|active| ids.iter().position(|&id| id == active))
            .unwrap_or(0);
        save_persisted_terminal_tabs_to(
            &default_terminal_tabs_state_path(),
            cwd,
            &PersistedWorktreeTerminals {
                titles,
                active_index,
            },
        );
    }

    /// Returns whether the dock header currently displays the maximized state (`⤡`).
    #[must_use]
    pub const fn is_maximized(&self) -> bool {
        self.is_maximized
    }

    /// Updates the maximized header indicator (`⤢` vs `⤡`).
    pub fn set_maximized(&mut self, maximized: bool, cx: &mut Context<'_, Self>) {
        if self.is_maximized != maximized {
            self.is_maximized = maximized;
            cx.notify();
        }
    }

    fn spawn_tab(&mut self, cx: &mut Context<'_, Self>) -> TerminalTabId {
        let launch = self.launch.clone();
        self.spawn_tab_with_launch(&launch, cx)
    }

    fn spawn_tab_with_launch(
        &mut self,
        launch: &TerminalLaunch,
        cx: &mut Context<'_, Self>,
    ) -> TerminalTabId {
        let id = self.tabs.add();
        let view = cx.new(|cx| TerminalView::new(launch, cx));
        let subscription = cx.subscribe(&view, move |dock, _view, event, cx| match event {
            TerminalViewEvent::Exited => dock.close_tab(id, cx),
            TerminalViewEvent::AttentionChanged(_) => {
                cx.emit(TerminalDockEvent::AttentionChanged);
                cx.notify();
            }
        });
        self.views.insert(id, (view, subscription));
        id
    }

    /// The headless tab model.
    #[must_use]
    pub const fn tabs(&self) -> &TerminalTabs {
        &self.tabs
    }

    /// Launch options currently used for new tabs in this dock.
    #[must_use]
    pub const fn launch(&self) -> &TerminalLaunch {
        &self.launch
    }

    /// Returns `true` when the given terminal tab currently needs user attention.
    #[must_use]
    pub fn tab_needs_attention(&self, id: TerminalTabId, cx: &gpui::App) -> bool {
        self.views
            .get(&id)
            .is_some_and(|(view, _)| view.read(cx).needs_attention())
    }

    /// Counts how many open terminal tabs in this dock currently need user attention.
    #[must_use]
    pub fn attention_count(&self, cx: &gpui::App) -> usize {
        self.tabs
            .ids()
            .filter(|id| self.tab_needs_attention(*id, cx))
            .count()
    }

    /// Returns the display title of the first tab that needs user attention, if any.
    #[must_use]
    pub fn first_attention_tab_title(&self, cx: &gpui::App) -> Option<String> {
        self.tabs
            .ids()
            .find(|id| self.tab_needs_attention(*id, cx))
            .and_then(|id| self.tabs.title(id))
    }

    /// Selects and focuses the first tab in this dock that needs user attention.
    pub fn focus_first_attention_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(target) = self.tabs.ids().find(|id| self.tab_needs_attention(*id, cx)) else {
            return false;
        };
        self.select_tab(target, window, cx);
        true
    }

    /// View of the active tab.
    #[must_use]
    pub fn active_view(&self) -> Option<&Entity<TerminalView>> {
        self.tabs
            .active()
            .and_then(|id| self.views.get(&id))
            .map(|(view, _)| view)
    }

    /// Whether keyboard focus is inside the terminal (a session or the rename field).
    #[must_use]
    pub fn contains_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.focus_handle.is_focused(window)
            || self
                .views
                .values()
                .any(|(view, _)| view.read(cx).focus_handle().is_focused(window))
    }

    /// Focuses the active session (or the dock when renaming).
    pub fn focus_active(&self, window: &mut Window, cx: &gpui::App) {
        if self.renaming.is_some() {
            window.focus(&self.focus_handle);
        } else if let Some(view) = self.active_view() {
            window.focus(view.read(cx).focus_handle());
        }
    }

    /// Injects UTF-8 text into the currently active terminal's PTY (`KOVA-155`).
    #[must_use]
    pub fn send_text_to_active(&self, text: &str, cx: &gpui::App) -> bool {
        self.active_view()
            .is_some_and(|view| view.read(cx).write_text(text))
    }

    /// Opens a new tab and focuses it (`Cmd+T`).
    pub fn new_tab(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.new_tab_with_command(None, None, window, cx);
    }

    /// Opens a new terminal tab with an optional custom title and startup command (e.g. `claude`,
    /// `codex`, `agy`) and focuses it.
    pub fn new_tab_with_command(
        &mut self,
        title: Option<&str>,
        startup_command: Option<&str>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.renaming = None;
        self.context_menu = None;
        self.new_tab_menu_open = false;
        let mut launch = self.launch.clone();
        launch.initial_command = startup_command.map(str::to_owned);
        let id = self.spawn_tab_with_launch(&launch, cx);
        if let Some(name) = title {
            self.tabs.rename(id, name);
        }
        self.persist_tabs();
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Closes the active tab (`Cmd+W`).
    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(id) = self.tabs.active() {
            self.close_tab(id, cx);
            self.focus_active(window, cx);
        }
    }

    /// Closes `id`, terminating its shell (the session's `Drop` sends `SIGHUP`).
    pub fn close_tab(&mut self, id: TerminalTabId, cx: &mut Context<'_, Self>) {
        if self.renaming.as_ref().is_some_and(|(r, _)| *r == id) {
            self.renaming = None;
        }
        if self.tabs.close(id) {
            self.views.remove(&id);
            self.persist_tabs();
            if self.tabs.is_empty() {
                cx.emit(TerminalDockEvent::AllClosed);
            }
            cx.notify();
        }
    }

    /// Activates tab `id` and focuses it.
    pub fn select_tab(
        &mut self,
        id: TerminalTabId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.tabs.select(id);
        self.persist_tabs();
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Starts renaming tab `id` in place.
    pub fn start_rename(
        &mut self,
        id: TerminalTabId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.tabs.select(id);
        let current = self.tabs.title(id).unwrap_or_default();
        self.renaming = Some((id, current));
        window.focus(&self.focus_handle);
        cx.notify();
    }

    /// Applies new launch options (settings change) to future tabs and the font to open ones.
    pub fn set_launch(&mut self, launch: TerminalLaunch, cx: &mut Context<'_, Self>) {
        let font_changed = launch.font_family != self.launch.font_family
            || (launch.font_size - self.launch.font_size).abs() > f32::EPSILON;
        if font_changed {
            for (view, _) in self.views.values() {
                view.update(cx, |view, cx| {
                    view.set_font(&launch.font_family, launch.font_size, cx);
                });
            }
        }
        self.launch = launch;
        cx.notify();
    }

    /// Runs `f` on the active session view.
    pub fn update_active<R>(
        &self,
        cx: &mut Context<'_, Self>,
        f: impl FnOnce(&mut TerminalView, &mut Context<'_, TerminalView>) -> R,
    ) -> Option<R> {
        let view = self.active_view()?.clone();
        Some(view.update(cx, f))
    }

    fn handle_rename_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some((id, buffer)) = self.renaming.as_mut() else {
            return;
        };
        let keystroke = &event.keystroke;
        let m = &keystroke.modifiers;
        if m.platform || m.control {
            return;
        }
        match keystroke.key.as_str() {
            "enter" => {
                let (id, name) = (*id, buffer.clone());
                self.tabs.rename(id, &name);
                self.persist_tabs();
                self.renaming = None;
                self.focus_active(window, cx);
            }
            "escape" => {
                self.renaming = None;
                self.focus_active(window, cx);
            }
            "backspace" => {
                buffer.pop();
            }
            _ => match keystroke.key_char.as_deref() {
                Some(text) if !text.chars().any(char::is_control) => buffer.push_str(text),
                _ => return,
            },
        }
        cx.stop_propagation();
        cx.notify();
    }
    #[allow(
        clippy::too_many_lines,
        reason = "declarative GPUI terminal tab with shell/agent vector icon, attention indicator, and hover close button"
    )]
    fn render_tab(
        &self,
        id: TerminalTabId,
        active: Option<TerminalTabId>,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let theme = cx.global::<KovaTheme>();
        let text_primary = hsla_from_rgba(theme.text().primary);
        let text_muted = hsla_from_rgba(theme.text().muted);
        let hover = hsla_from_rgba(theme.surfaces().hover);
        let indicator = hsla_from_rgba(theme.borders().tab_indicator);
        let input_bg = hsla_from_rgba(theme.surfaces().input);
        let is_active = Some(id) == active;
        let needs_attention = self.tab_needs_attention(id, cx);
        let attention_amber = hsla_from_rgba(theme.status().blocked_staging);
        let raw_title = self.tabs.title(id).unwrap_or_default();
        let label = match &self.renaming {
            Some((rid, buffer)) if *rid == id => format!("{buffer}▏"),
            _ => raw_title.clone(),
        };
        let renaming = self.renaming.as_ref().is_some_and(|(rid, _)| *rid == id);
        let tab_icon_color = if needs_attention {
            attention_amber
        } else if is_active {
            text_primary
        } else {
            text_muted
        };
        let is_agent_tab = {
            let lower = raw_title.to_ascii_lowercase();
            lower.contains("claude") || lower.contains("codex") || lower.contains("antigravity")
        };
        let tab_glyph = vector_icon(12.0, 12.0, move |ox, oy, window| {
            if is_agent_tab {
                // Crisp 4-point sparkle diamond for AI agent tabs
                stroke_segments(
                    window,
                    1.2,
                    tab_icon_color,
                    &[&[
                        (6.0, 1.5),
                        (7.6, 4.4),
                        (10.5, 6.0),
                        (7.6, 7.6),
                        (6.0, 10.5),
                        (4.4, 7.6),
                        (1.5, 6.0),
                        (4.4, 4.4),
                        (6.0, 1.5),
                    ]],
                    ox,
                    oy,
                );
            } else {
                // Crisp `>_` shell glyph for standard terminal tabs
                stroke_segments(
                    window,
                    1.25,
                    tab_icon_color,
                    &[
                        &[(2.0, 3.2), (5.0, 6.0), (2.0, 8.8)],
                        &[(6.0, 8.8), (10.0, 8.8)],
                    ],
                    ox,
                    oy,
                );
            }
        });
        let close_glyph = vector_icon(10.0, 10.0, move |ox, oy, window| {
            stroke_segments(
                window,
                1.3,
                text_muted,
                &[&[(2.2, 2.2), (7.8, 7.8)], &[(7.8, 2.2), (2.2, 7.8)]],
                ox,
                oy,
            );
        });
        let mut tab = div()
            .id(SharedString::from(format!("terminal-tab-{}", id.0)))
            .group("terminal-tab")
            .h_full()
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(px(12.0))
            .cursor_pointer()
            .hover(|s| s.bg(hover))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |dock, _, _, cx| {
                    cx.stop_propagation();
                    dock.context_menu = Some(id);
                    cx.notify();
                }),
            )
            .on_click(cx.listener(move |dock, event: &ClickEvent, window, cx| {
                dock.context_menu = None;
                if event.click_count() >= 2 {
                    dock.start_rename(id, window, cx);
                } else {
                    dock.select_tab(id, window, cx);
                }
            }));
        tab = if is_active {
            tab.text_color(text_primary)
                .font_weight(FontWeight::MEDIUM)
                .border_b_2()
                .border_color(if needs_attention {
                    attention_amber
                } else {
                    indicator
                })
        } else if needs_attention {
            tab.text_color(attention_amber)
                .font_weight(FontWeight::SEMIBOLD)
                .border_b_2()
                .border_color(attention_amber)
        } else {
            tab.text_color(text_muted)
        };
        if renaming {
            tab = tab.bg(input_bg);
        }
        if needs_attention {
            tab = tab.child(
                div()
                    .id(SharedString::from(format!(
                        "terminal-tab-attention-{}",
                        id.0
                    )))
                    .w(px(14.0))
                    .h(px(14.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(7.0))
                    .bg(attention_amber)
                    .text_size(px(9.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(gpui::hsla(0.0, 0.0, 0.08, 1.0))
                    .child("!"),
            );
        } else {
            tab = tab.child(tab_glyph);
        }
        let mut close_btn = div()
            .id(SharedString::from(format!("terminal-tab-close-{}", id.0)))
            .w(px(16.0))
            .h(px(16.0))
            .rounded(px(4.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|s| s.bg(hover))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |dock, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                dock.close_tab(id, cx);
                dock.focus_active(window, cx);
            }))
            .child(close_glyph);
        if !is_active {
            close_btn = close_btn
                .opacity(0.0)
                .group_hover("terminal-tab", |s| s.opacity(1.0));
        }
        tab.child(label).child(close_btn)
    }

    fn render_window_controls(
        &self,
        text_primary: gpui::Hsla,
        text_muted: gpui::Hsla,
        hover: gpui::Hsla,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let theme = cx.global::<KovaTheme>();
        let icon_color = if self.is_maximized {
            text_primary
        } else {
            hsla_from_rgba(theme.text().secondary)
        };
        let min_color = hsla_from_rgba(theme.text().secondary);
        let is_maximized = self.is_maximized;
        let maximize_icon = vector_icon(14.0, 14.0, move |ox, oy, window| {
            if is_maximized {
                // Restore / unmaximize arrows pointing inward
                stroke_segments(
                    window,
                    1.5,
                    icon_color,
                    &[
                        &[(1.5, 12.5), (5.5, 8.5)],
                        &[(2.5, 8.5), (5.5, 8.5), (5.5, 11.5)],
                        &[(12.5, 1.5), (8.5, 5.5)],
                        &[(8.5, 2.5), (8.5, 5.5), (11.5, 5.5)],
                    ],
                    ox,
                    oy,
                );
            } else {
                // Expand / maximize arrows pointing outward
                stroke_segments(
                    window,
                    1.5,
                    icon_color,
                    &[
                        &[(8.2, 5.8), (12.2, 1.8)],
                        &[(8.8, 1.8), (12.2, 1.8), (12.2, 5.2)],
                        &[(5.8, 8.2), (1.8, 12.2)],
                        &[(1.8, 8.8), (1.8, 12.2), (5.2, 12.2)],
                    ],
                    ox,
                    oy,
                );
            }
        });
        let minimize_icon = vector_icon(14.0, 14.0, move |ox, oy, window| {
            stroke_segments(
                window,
                1.6,
                min_color,
                &[&[(2.5, 7.5), (11.5, 7.5)]],
                ox,
                oy,
            );
        });
        let _ = text_muted;
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.0))
            .pr(px(6.0))
            .child(
                div()
                    .id("terminal-toggle-maximize")
                    .w(px(26.0))
                    .h(px(24.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|_dock, _: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        cx.emit(TerminalDockEvent::ToggleMaximize);
                    }))
                    .child(maximize_icon),
            )
            .child(
                div()
                    .id("terminal-minimize")
                    .w(px(26.0))
                    .h(px(24.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|_dock, _: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        cx.emit(TerminalDockEvent::Minimize);
                    }))
                    .child(minimize_icon),
            )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders Terminal + Start an agent menu with vector icons for Claude Code, Codex, and Antigravity"
    )]
    fn render_new_tab_menu(
        text_primary: gpui::Hsla,
        text_muted: gpui::Hsla,
        hover: gpui::Hsla,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let theme = cx.global::<KovaTheme>();
        let elevated_bg = hsla_from_rgba(theme.surfaces().elevated);
        let border_strong = hsla_from_rgba(theme.borders().strong);
        let border_subtle = hsla_from_rgba(theme.borders().subtle);

        let item = |id: &'static str,
                    icon: gpui::AnyElement,
                    label: &'static str,
                    shortcut: &'static str,
                    title: Option<&'static str>,
                    cmd: Option<&'static str>| {
            div()
                .id(id)
                .px(px(10.0))
                .py(px(6.0))
                .flex()
                .items_center()
                .gap(px(9.0))
                .text_size(px(12.0))
                .text_color(text_primary)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |dock, _, window, cx| {
                        cx.stop_propagation();
                        dock.new_tab_with_command(title, cmd, window, cx);
                    }),
                )
                .child(
                    div()
                        .w(px(16.0))
                        .h(px(16.0))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon),
                )
                .child(div().flex_1().child(label))
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.0))
                        .text_color(text_muted)
                        .child(shortcut),
                )
        };

        div()
            .id("terminal-new-tab-menu")
            .absolute()
            .top(px(TERMINAL_TAB_STRIP_HEIGHT_PX + 2.0))
            .left(px(8.0))
            .min_w(px(210.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .bg(elevated_bg)
            .border_1()
            .border_color(border_strong)
            .shadow_lg()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(item(
                "terminal-new-menu-shell",
                render_agent_menu_icon(AgentMenuIcon::Terminal, text_primary),
                "Terminal",
                if cfg!(target_os = "macos") {
                    "⌘T"
                } else {
                    "Ctrl+T"
                },
                None,
                None,
            ))
            .child(div().h(px(1.0)).my(px(4.0)).bg(border_subtle))
            .child(
                div()
                    .px(px(10.0))
                    .py(px(3.0))
                    .text_size(px(10.5))
                    .text_color(text_muted)
                    .child("Start an agent"),
            )
            .child(item(
                "terminal-new-menu-claude",
                render_agent_menu_icon(AgentMenuIcon::Claude, text_primary),
                "Claude Code",
                "1",
                Some("Claude"),
                Some("claude"),
            ))
            .child(item(
                "terminal-new-menu-codex",
                render_agent_menu_icon(AgentMenuIcon::Codex, text_primary),
                "Codex",
                "2",
                Some("Codex"),
                Some("codex"),
            ))
            .child(item(
                "terminal-new-menu-antigravity",
                render_agent_menu_icon(AgentMenuIcon::Antigravity, text_primary),
                "Antigravity",
                "3",
                Some("Antigravity"),
                Some("agy"),
            ))
    }

    fn render_tab_context_menu(
        menu_tab_id: TerminalTabId,
        text_primary: gpui::Hsla,
        text_muted: gpui::Hsla,
        hover: gpui::Hsla,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let theme = cx.global::<KovaTheme>();
        let elevated_bg = hsla_from_rgba(theme.surfaces().elevated);
        let border_strong = hsla_from_rgba(theme.borders().strong);
        div()
            .id("terminal-tab-context-menu")
            .absolute()
            .top(px(TERMINAL_TAB_STRIP_HEIGHT_PX + 2.0))
            .left(px(8.0))
            .min_w(px(140.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(elevated_bg)
            .border_1()
            .border_color(border_strong)
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .id("terminal-tab-menu-rename")
                    .px(px(10.0))
                    .py(px(5.0))
                    .text_size(px(12.0))
                    .text_color(text_primary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |dock, _, window, cx| {
                            cx.stop_propagation();
                            dock.context_menu = None;
                            dock.start_rename(menu_tab_id, window, cx);
                        }),
                    )
                    .child("Rename"),
            )
            .child(
                div()
                    .id("terminal-tab-menu-close")
                    .px(px(10.0))
                    .py(px(5.0))
                    .text_size(px(12.0))
                    .text_color(text_muted)
                    .cursor_pointer()
                    .hover(move |s| s.text_color(text_primary).bg(hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |dock, _, window, cx| {
                            cx.stop_propagation();
                            dock.context_menu = None;
                            dock.close_tab(menu_tab_id, cx);
                            dock.focus_active(window, cx);
                        }),
                    )
                    .child("Close Tab"),
            )
    }
}

impl Render for TerminalDock {
    #[allow(
        clippy::too_many_lines,
        reason = "renders terminal tab strip, + menu button, body, and floating menus"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let theme = cx.global::<KovaTheme>();
        let text_primary = hsla_from_rgba(theme.text().primary);
        let text_muted = hsla_from_rgba(theme.text().muted);
        let hover = hsla_from_rgba(theme.surfaces().hover);
        let border = hsla_from_rgba(theme.borders().subtle);
        let input_bg = hsla_from_rgba(theme.surfaces().input);
        let island_bg = hsla_from_rgba(theme.surfaces().island);
        let active = self.tabs.active();

        let tabs: Vec<_> = self
            .tabs
            .ids()
            .map(|id| self.render_tab(id, active, cx))
            .collect();

        let new_tab = div()
            .id("terminal-new-tab")
            .flex_none()
            .px(px(8.0))
            .h_full()
            .flex()
            .items_center()
            .text_size(px(14.0))
            .text_color(if self.new_tab_menu_open {
                text_primary
            } else {
                text_muted
            })
            .cursor_pointer()
            .hover(|s| s.text_color(text_primary).bg(hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|dock, _, _, cx| {
                    cx.stop_propagation();
                    dock.context_menu = None;
                    dock.new_tab_menu_open = !dock.new_tab_menu_open;
                    cx.notify();
                }),
            )
            .child("+");

        let spacer = div()
            .id("terminal-tab-strip-spacer")
            .flex_1()
            .min_w(px(12.0))
            .h_full()
            .cursor_pointer()
            .on_click(cx.listener(|_dock, event: &ClickEvent, _window, cx| {
                if event.click_count() >= 2 {
                    cx.stop_propagation();
                    cx.emit(TerminalDockEvent::ToggleMaximize);
                }
            }));

        let window_controls = self.render_window_controls(text_primary, text_muted, hover, cx);

        let body = self.active_view().map(|view| {
            div()
                .flex_1()
                .min_h(px(0.0))
                .min_w(px(0.0))
                .overflow_hidden()
                .bg(input_bg)
                .child(view.clone())
        });

        let context_menu = self.context_menu.map(|menu_tab_id| {
            Self::render_tab_context_menu(menu_tab_id, text_primary, text_muted, hover, cx)
        });
        let new_tab_menu = self
            .new_tab_menu_open
            .then(|| Self::render_new_tab_menu(text_primary, text_muted, hover, cx));

        div()
            .id("terminal-dock")
            .relative()
            .key_context("TerminalDock")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_rename_key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|dock, _, _, cx| {
                    let closed_ctx = dock.context_menu.take().is_some();
                    let closed_new = std::mem::take(&mut dock.new_tab_menu_open);
                    if closed_ctx || closed_new {
                        cx.notify();
                    }
                }),
            )
            .size_full()
            .min_h(px(0.0))
            .min_w(px(0.0))
            .overflow_hidden()
            .bg(input_bg)
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(TERMINAL_TAB_STRIP_HEIGHT_PX))
                    .flex_none()
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .bg(island_bg)
                    .border_b_1()
                    .border_color(border)
                    .children(tabs)
                    .child(new_tab)
                    .child(spacer)
                    .child(window_controls),
            )
            .children(body)
            .children(context_menu)
            .children(new_tab_menu)
    }
}

#[derive(Debug, Clone, Copy)]
enum AgentMenuIcon {
    Terminal,
    Claude,
    Codex,
    Antigravity,
}

fn render_agent_menu_icon(kind: AgentMenuIcon, fg: gpui::Hsla) -> gpui::AnyElement {
    let icon_rgba = |r: u8, g: u8, b: u8| hsla_from_rgba(kova_theme::RgbaColor::rgb(r, g, b));
    match kind {
        AgentMenuIcon::Terminal => vector_icon(16.0, 16.0, move |ox, oy, window| {
            stroke_segments(
                window,
                1.6,
                fg,
                &[
                    &[(2.2, 4.5), (6.6, 8.0), (2.2, 11.5)],
                    &[(7.8, 12.0), (13.4, 12.0)],
                ],
                ox,
                oy,
            );
        }),
        AgentMenuIcon::Claude => vector_icon(16.0, 16.0, move |ox, oy, window| {
            let coral = icon_rgba(0xD9, 0x77, 0x57);
            let eye = icon_rgba(0x16, 0x17, 0x1A);
            // Pixel-crab Claude Code body
            paint_rounded_rect(window, (ox, oy), (2.5, 3.8, 11.0, 6.8), 1.4, coral);
            // Side arms
            paint_rounded_rect(window, (ox, oy), (1.0, 6.0, 2.0, 2.6), 0.5, coral);
            paint_rounded_rect(window, (ox, oy), (13.0, 6.0, 2.0, 2.6), 0.5, coral);
            // Four legs
            paint_rounded_rect(window, (ox, oy), (3.2, 10.2, 1.6, 2.8), 0.4, coral);
            paint_rounded_rect(window, (ox, oy), (5.8, 10.2, 1.6, 2.8), 0.4, coral);
            paint_rounded_rect(window, (ox, oy), (8.6, 10.2, 1.6, 2.8), 0.4, coral);
            paint_rounded_rect(window, (ox, oy), (11.2, 10.2, 1.6, 2.8), 0.4, coral);
            // Eyes
            paint_rounded_rect(window, (ox, oy), (4.8, 5.8, 1.6, 2.2), 0.4, eye);
            paint_rounded_rect(window, (ox, oy), (9.6, 5.8, 1.6, 2.2), 0.4, eye);
        }),
        AgentMenuIcon::Codex => vector_icon(16.0, 16.0, move |ox, oy, window| {
            let bg = icon_rgba(0x5B, 0x7C, 0xFA);
            let white = icon_rgba(0xFF, 0xFF, 0xFF);
            paint_rounded_rect(window, (ox, oy), (1.2, 1.6, 13.6, 12.8), 3.4, bg);
            stroke_segments(
                window,
                1.5,
                white,
                &[
                    &[(4.5, 5.8), (7.4, 8.0), (4.5, 10.2)],
                    &[(8.4, 10.6), (11.8, 10.6)],
                ],
                ox,
                oy,
            );
        }),
        AgentMenuIcon::Antigravity => vector_icon(16.0, 16.0, move |ox, oy, window| {
            let red = icon_rgba(0xEA, 0x43, 0x35);
            let yellow = icon_rgba(0xFB, 0xBC, 0x05);
            let green = icon_rgba(0x34, 0xA8, 0x53);
            let blue = icon_rgba(0x42, 0x85, 0xF4);
            // Multi-color Antigravity wave arch
            stroke_segments(window, 2.2, blue, &[&[(2.2, 13.0), (5.2, 7.2)]], ox, oy);
            stroke_segments(window, 2.2, red, &[&[(5.2, 7.2), (8.0, 3.2)]], ox, oy);
            stroke_segments(window, 2.2, yellow, &[&[(8.0, 3.2), (10.8, 7.2)]], ox, oy);
            stroke_segments(window, 2.2, green, &[&[(10.8, 7.2), (13.8, 13.0)]], ox, oy);
            stroke_segments(window, 1.5, blue, &[&[(4.8, 9.6), (11.2, 9.6)]], ox, oy);
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_open_close_and_reactivate_neighbours() {
        let mut tabs = TerminalTabs::default();
        let a = tabs.add();
        let b = tabs.add();
        let c = tabs.add();
        assert_eq!(tabs.active(), Some(c));
        assert_eq!(tabs.title(a).as_deref(), Some("Local"));
        assert_eq!(tabs.title(b).as_deref(), Some("Local (2)"));
        tabs.select(b);
        assert!(tabs.close(b));
        assert_eq!(tabs.active(), Some(c), "right neighbour becomes active");
        assert!(tabs.close(c));
        assert_eq!(tabs.active(), Some(a), "last tab becomes active");
        assert!(!tabs.close(c), "closing twice is a no-op");
        assert!(tabs.close(a));
        assert!(tabs.is_empty());
        assert_eq!(tabs.active(), None);
    }

    #[test]
    fn rename_and_reset_title() {
        let mut tabs = TerminalTabs::default();
        let id = tabs.add();
        tabs.rename(id, "  gradle  ");
        assert_eq!(tabs.title(id).as_deref(), Some("gradle"));
        tabs.rename(id, " ");
        assert_eq!(tabs.title(id).as_deref(), Some("Local"));
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs.ids().collect::<Vec<_>>(), vec![id]);
    }

    #[test]
    fn ordinals_follow_the_highest_open_tab() {
        let mut tabs = TerminalTabs::default();
        let a = tabs.add();
        let b = tabs.add();
        tabs.close(b);
        let c = tabs.add();
        assert_eq!(tabs.title(c).as_deref(), Some("Local (2)"));
        tabs.close(a);
        tabs.close(c);
        let d = tabs.add();
        assert_eq!(tabs.title(d).as_deref(), Some("Local"));
    }

    #[test]
    fn worktree_sessions_isolate_cwd_and_tabs_across_worktree_switches() {
        let settings = KovaSettings::default();
        let wt_a = PathBuf::from("/workspace/repo");
        let wt_b = PathBuf::from("/workspace/repo/.worktrees/feat-auth");
        let mut sessions = WorktreeTerminalSessions::default();

        // First access to worktree A creates one tab with cwd = wt_a.
        let (launch_a, tabs_a) = sessions.ensure(&wt_a, &settings);
        assert_eq!(launch_a.cwd.as_deref(), Some(wt_a.as_path()));
        let tab_a1 = tabs_a.active().unwrap_or(TerminalTabId(0));
        let tab_a2 = tabs_a.add();
        tabs_a.rename(tab_a2, "cargo-watch");
        assert_eq!(tabs_a.len(), 2);

        // Switching to worktree B creates an isolated dock with cwd = wt_b and its own single tab.
        let (launch_b, tabs_b) = sessions.ensure(&wt_b, &settings);
        assert_eq!(launch_b.cwd.as_deref(), Some(wt_b.as_path()));
        assert_eq!(tabs_b.len(), 1);
        assert_eq!(
            tabs_b.active().and_then(|id| tabs_b.title(id)).as_deref(),
            Some("Local")
        );

        // Switching back to worktree A preserves A's 2 tabs, custom title, and active selection.
        let (launch_a_again, tabs_a_again) = sessions.ensure(&wt_a, &settings);
        assert_eq!(launch_a_again.cwd.as_deref(), Some(wt_a.as_path()));
        assert_eq!(tabs_a_again.len(), 2);
        assert_eq!(tabs_a_again.active(), Some(tab_a2));
        assert_eq!(tabs_a_again.title(tab_a1).as_deref(), Some("Local"));
        assert_eq!(tabs_a_again.title(tab_a2).as_deref(), Some("cargo-watch"));
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn worktree_sessions_isolate_projects_and_cleanup_without_leaks() {
        let mut settings = KovaSettings::default();
        let proj1_main = PathBuf::from("/projects/alpha");
        let proj2_main = PathBuf::from("/projects/beta");
        let mut sessions = WorktreeTerminalSessions::default();

        let (l1, t1) = sessions.ensure(&proj1_main, &settings);
        assert_eq!(l1.cwd.as_deref(), Some(proj1_main.as_path()));
        let p1_tab = t1.active().unwrap_or(TerminalTabId(0));

        let (l2, t2) = sessions.ensure(&proj2_main, &settings);
        assert_eq!(l2.cwd.as_deref(), Some(proj2_main.as_path()));
        let p2_tab = t2.active().unwrap_or(TerminalTabId(0));
        t2.add();
        assert_eq!(sessions.len(), 2);

        // Updating settings preserves each worktree's own cwd while updating font size.
        settings.terminal.font_size = 14.0;
        sessions.update_settings(&settings);
        let Some((l1_updated, _)) = sessions.get(&proj1_main) else {
            panic!("project 1 terminal should remain tracked");
        };
        let Some((l2_updated, _)) = sessions.get(&proj2_main) else {
            panic!("project 2 terminal should remain tracked");
        };
        assert_eq!(l1_updated.cwd.as_deref(), Some(proj1_main.as_path()));
        assert_eq!(l2_updated.cwd.as_deref(), Some(proj2_main.as_path()));
        assert!((l1_updated.font_size - 14.0).abs() < f32::EPSILON);
        assert!((l2_updated.font_size - 14.0).abs() < f32::EPSILON);

        // Closing the last tab in project 1 removes its entry without touching project 2.
        assert!(sessions.close_tab(&proj1_main, p1_tab));
        assert!(!sessions.contains(&proj1_main));
        assert!(sessions.contains(&proj2_main));
        assert_eq!(sessions.len(), 1);

        // Closing one of two tabs in project 2 keeps project 2 alive.
        assert!(!sessions.close_tab(&proj2_main, p2_tab));
        assert!(sessions.contains(&proj2_main));

        // Explicit removal cleans up project 2 completely.
        assert!(sessions.remove(&proj2_main));
        assert!(sessions.is_empty());
        assert!(!sessions.remove(&proj2_main));
    }

    #[test]
    fn terminal_panel_mode_toggle_maximize_transitions() {
        let mut state = TerminalPanelState::default();
        assert_eq!(state.mode(), TerminalPanelMode::Split);
        assert!(state.is_open());
        assert!(!state.is_maximized());

        // Split <-> Maximized
        assert_eq!(state.toggle_maximize(), TerminalPanelMode::Maximized);
        assert!(state.is_open());
        assert!(state.is_maximized());

        assert_eq!(state.toggle_maximize(), TerminalPanelMode::Split);
        assert!(state.is_open());
        assert!(!state.is_maximized());

        // Collapsed -> Maximized
        assert_eq!(state.minimize(), TerminalPanelMode::Collapsed);
        assert!(!state.is_open());
        assert_eq!(state.toggle_maximize(), TerminalPanelMode::Maximized);
        assert!(state.is_maximized());
    }

    #[test]
    fn terminal_panel_mode_minimize_and_toggle_open_remember_last_open_mode() {
        let mut state = TerminalPanelState::default();

        // Minimize from Split -> ToggleOpen restores Split
        assert_eq!(state.minimize(), TerminalPanelMode::Collapsed);
        assert_eq!(state.last_open_mode(), TerminalPanelMode::Split);
        assert_eq!(state.toggle_open(), TerminalPanelMode::Split);
        assert_eq!(state.mode(), TerminalPanelMode::Split);

        // Minimize from Maximized -> ToggleOpen restores Maximized
        assert_eq!(state.toggle_maximize(), TerminalPanelMode::Maximized);
        assert_eq!(state.minimize(), TerminalPanelMode::Collapsed);
        assert_eq!(state.last_open_mode(), TerminalPanelMode::Maximized);
        // Repeated minimize while Collapsed does not overwrite last_open_mode
        assert_eq!(state.minimize(), TerminalPanelMode::Collapsed);
        assert_eq!(state.last_open_mode(), TerminalPanelMode::Maximized);
        assert_eq!(state.toggle_open(), TerminalPanelMode::Maximized);

        // ToggleOpen while open collapses and remembers Maximized
        assert_eq!(state.toggle_open(), TerminalPanelMode::Collapsed);
        assert_eq!(state.open(), TerminalPanelMode::Maximized);
    }

    #[test]
    fn terminal_panel_mode_unmaximize_for_editor_only_affects_maximized() {
        let mut state = TerminalPanelState::default();

        // Split is unchanged
        assert!(!state.unmaximize_for_editor());
        assert_eq!(state.mode(), TerminalPanelMode::Split);

        // Maximized transitions to Split and updates remembered open state
        state.toggle_maximize();
        assert!(state.unmaximize_for_editor());
        assert_eq!(state.mode(), TerminalPanelMode::Split);
        assert_eq!(state.last_open_mode(), TerminalPanelMode::Split);

        // Collapsed is unchanged
        state.minimize();
        assert!(!state.unmaximize_for_editor());
        assert_eq!(state.mode(), TerminalPanelMode::Collapsed);
    }

    #[test]
    fn persisted_terminal_tabs_roundtrip_per_worktree() {
        let dir = std::env::temp_dir().join(format!("kova-term-tabs-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let state_file = dir.join("terminal_tabs.tsv");
        let wt_a = dir.join("wt-a");
        let wt_b = dir.join("wt-b");
        std::fs::create_dir_all(&wt_a).expect("wt_a");
        std::fs::create_dir_all(&wt_b).expect("wt_b");

        save_persisted_terminal_tabs_to(
            &state_file,
            &wt_a,
            &PersistedWorktreeTerminals {
                titles: vec!["Claude".to_owned(), "Gradle".to_owned()],
                active_index: 1,
            },
        );
        save_persisted_terminal_tabs_to(
            &state_file,
            &wt_b,
            &PersistedWorktreeTerminals {
                titles: vec!["Local".to_owned()],
                active_index: 0,
            },
        );

        let loaded_a = load_persisted_terminal_tabs_from(&state_file, &wt_a).expect("wt_a");
        assert_eq!(loaded_a.titles, vec!["Claude", "Gradle"]);
        assert_eq!(loaded_a.active_index, 1);

        let loaded_b = load_persisted_terminal_tabs_from(&state_file, &wt_b).expect("wt_b");
        assert_eq!(loaded_b.titles, vec!["Local"]);
        assert_eq!(loaded_b.active_index, 0);

        drop(std::fs::remove_dir_all(&dir));
    }
}
