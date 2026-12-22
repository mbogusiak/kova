//! Headless `Database` & Schema Explorer tree model, vector icons, and virtualized GPUI dock (`KOVA-067`).

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AppContext as _, ClickEvent, ClipboardItem, Context, Div, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, Keystroke, MouseButton, MouseDownEvent,
    ParentElement as _, PathBuilder, ScrollStrategy, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px, uniform_list,
};
use kova_core::{ProjectId, WorktreeId};
use kova_theme::{PluginVariant, ThemePolarity};

use crate::controls::{Button, ControlPalette, TextInputEvent, TextInputState};
use crate::database::{
    ColumnMeta, ConnectionStatus, DataSourceConfig, DataSourceId, DataSourceSecrets,
    DataSourceSummary, DatabaseCommand, DatabaseEvent, DbEngine, DbObjectKind,
    DiscoveredDataSource, EnvironmentTag, ForeignKeyRef, FunctionMeta, IndexMeta, LoadState,
    RefreshScope, SchemaMeta, SchemaObjects, SequenceMeta, TableMeta, ViewMeta,
};
use crate::dock::project_icons::{
    paint_folder_outline, paint_outlined_rounded_rect, pt, render_chevron,
    render_collapse_all_icon, render_hide_icon, stroke_segments, vector_icon,
};
use crate::dock::tool_icons::paint_database_cylinder_icon;
use crate::dock::{DockToolId, FocusedRegion};
use crate::shell::{DOCK_HEADER_HEIGHT_PX, Palette, WorkspaceShell};
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Fixed row height of each entry in the virtualized database tree (`24.0 px`).
pub const DB_ROW_HEIGHT_PX: f32 = 24.0;
/// Horizontal indentation per tree nesting depth (`14.0 px`).
pub const DB_TREE_INDENT_PX: f32 = 14.0;
/// Height of the inline filter bar below the Database dock header (`26.0 px`).
pub const DB_FILTER_BAR_HEIGHT_PX: f32 = 26.0;
/// Default row limit passed to `DatabaseCommand::JumpToData`.
pub const DB_JUMP_TO_DATA_LIMIT: usize = 100;

/// Schema category folder grouping objects inside a schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbCategoryKind {
    /// Base tables (`Tables`).
    Tables,
    /// SQL views (`Views`).
    Views,
    /// Table indexes (`Indexes`).
    Indexes,
    /// Auto-increment / named sequences (`Sequences`).
    Sequences,
    /// Stored functions & procedures (`Functions`).
    Functions,
}

impl DbCategoryKind {
    /// All schema object categories in canonical display order.
    pub const ALL: [Self; 5] = [
        Self::Tables,
        Self::Views,
        Self::Indexes,
        Self::Sequences,
        Self::Functions,
    ];

    /// Human-readable category folder title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Tables => "Tables",
            Self::Views => "Views",
            Self::Indexes => "Indexes",
            Self::Sequences => "Sequences",
            Self::Functions => "Functions",
        }
    }

    /// Engine-adapted category folder title (`Collections` for `MongoDB`, `Keys` for `Redis`).
    #[must_use]
    pub const fn title_for_engine(self, engine: DbEngine) -> &'static str {
        match (self, engine) {
            (Self::Tables, DbEngine::MongoDb) => "Collections",
            (Self::Tables, DbEngine::Redis) => "Keys",
            _ => self.title(),
        }
    }

    /// Relevant categories displayed for `engine`.
    #[must_use]
    pub const fn categories_for_engine(engine: DbEngine) -> &'static [Self] {
        match engine {
            DbEngine::MongoDb => &[Self::Tables, Self::Indexes],
            DbEngine::Redis => &[Self::Tables],
            DbEngine::PostgreSql | DbEngine::MySql | DbEngine::MariaDb | DbEngine::Sqlite => {
                &Self::ALL
            }
        }
    }
}

/// Informational / loading / error placeholder child row in the lazy tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PlaceholderKind {
    /// Async metadata introspection is running (`Loading metadata…`).
    Loading,
    /// Metadata load failed with a user-facing error message.
    Error(String),
    /// Container loaded with zero child objects.
    Empty,
}

/// Stable identifier of any node inside [`DatabaseExplorerModel`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DbNodeKey {
    /// Top-level configured data source.
    DataSource(DataSourceId),
    /// Schema / catalog namespace inside a data source.
    Schema(DataSourceId, String),
    /// Object category folder inside a schema (`Tables`, `Views`, ...).
    Category(DataSourceId, String, DbCategoryKind),
    /// Table node `(source_id, schema, table)`.
    Table(DataSourceId, String, String),
    /// View node `(source_id, schema, view)`.
    View(DataSourceId, String, String),
    /// Column node `(source_id, schema, table_or_view, column)`.
    Column(DataSourceId, String, String, String),
    /// Index node `(source_id, schema, index)`.
    Index(DataSourceId, String, String),
    /// Sequence node `(source_id, schema, sequence)`.
    Sequence(DataSourceId, String, String),
    /// Function / procedure node `(source_id, schema, function)`.
    Function(DataSourceId, String, String),
    /// Placeholder row under `parent`.
    Placeholder(Box<DbNodeKey>, PlaceholderKind),
}

impl DbNodeKey {
    /// Returns the owning [`DataSourceId`] of this node.
    #[must_use]
    pub fn source_id(&self) -> &DataSourceId {
        match self {
            Self::DataSource(id)
            | Self::Schema(id, _)
            | Self::Category(id, _, _)
            | Self::Table(id, _, _)
            | Self::View(id, _, _)
            | Self::Column(id, _, _, _)
            | Self::Index(id, _, _)
            | Self::Sequence(id, _, _)
            | Self::Function(id, _, _) => id,
            Self::Placeholder(parent, _) => parent.source_id(),
        }
    }

    /// Returns the enclosing schema name when applicable.
    #[must_use]
    pub fn schema_name(&self) -> Option<&str> {
        match self {
            Self::DataSource(_) => None,
            Self::Schema(_, s)
            | Self::Category(_, s, _)
            | Self::Table(_, s, _)
            | Self::View(_, s, _)
            | Self::Column(_, s, _, _)
            | Self::Index(_, s, _)
            | Self::Sequence(_, s, _)
            | Self::Function(_, s, _) => Some(s.as_str()),
            Self::Placeholder(parent, _) => parent.schema_name(),
        }
    }

    /// Returns the simple object name of this node, if it represents a named entity.
    #[must_use]
    pub fn object_name(&self) -> Option<&str> {
        match self {
            Self::DataSource(id) => Some(id.as_str()),
            Self::Schema(_, s) => Some(s.as_str()),
            Self::Category(_, _, kind) => Some(kind.title()),
            Self::Table(_, _, name)
            | Self::View(_, _, name)
            | Self::Column(_, _, _, name)
            | Self::Index(_, _, name)
            | Self::Sequence(_, _, name)
            | Self::Function(_, _, name) => Some(name.as_str()),
            Self::Placeholder(_, _) => None,
        }
    }

    /// Returns the parent node key used for `←` ascend navigation.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        match self {
            Self::DataSource(_) => None,
            Self::Schema(id, _) => Some(Self::DataSource(id.clone())),
            Self::Category(id, schema, _) => Some(Self::Schema(id.clone(), schema.clone())),
            Self::Table(id, schema, _) => Some(Self::Category(
                id.clone(),
                schema.clone(),
                DbCategoryKind::Tables,
            )),
            Self::View(id, schema, _) => Some(Self::Category(
                id.clone(),
                schema.clone(),
                DbCategoryKind::Views,
            )),
            Self::Index(id, schema, _) => Some(Self::Category(
                id.clone(),
                schema.clone(),
                DbCategoryKind::Indexes,
            )),
            Self::Sequence(id, schema, _) => Some(Self::Category(
                id.clone(),
                schema.clone(),
                DbCategoryKind::Sequences,
            )),
            Self::Function(id, schema, _) => Some(Self::Category(
                id.clone(),
                schema.clone(),
                DbCategoryKind::Functions,
            )),
            Self::Column(id, schema, table, _) => {
                Some(Self::Table(id.clone(), schema.clone(), table.clone()))
            }
            Self::Placeholder(parent, _) => Some((**parent).clone()),
        }
    }
}

/// Display payload for a flattened [`DbTreeRow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbTreeRowKind {
    /// Top-level data source row.
    DataSource {
        /// Database engine.
        engine: DbEngine,
        /// Live connection status.
        status: ConnectionStatus,
        /// Environment tag (`PROD`, `STG`, `DEV`, `None`).
        environment: EnvironmentTag,
        /// Whether read-only safety lock is enabled.
        read_only: bool,
        /// Optional server version suffix.
        server_version: Option<String>,
    },
    /// Database schema / namespace row.
    Schema {
        /// Whether objects are currently loading.
        loading: bool,
    },
    /// Category folder (`Tables (12)`).
    Category {
        /// Category kind.
        kind: DbCategoryKind,
        /// Child object count if loaded.
        count: Option<usize>,
    },
    /// Table row.
    Table {
        /// Estimated row count from catalog statistics.
        estimated_rows: Option<u64>,
    },
    /// View row.
    View,
    /// Table or view column row.
    Column {
        /// SQL data type string.
        data_type: String,
        /// Whether `NULL` values are permitted.
        nullable: bool,
        /// Whether this column is part of the primary key.
        is_primary_key: bool,
        /// Optional outgoing foreign key reference.
        foreign_key: Option<ForeignKeyRef>,
        /// Optional default SQL expression.
        default_expr: Option<String>,
    },
    /// Index row.
    Index {
        /// Whether the index enforces uniqueness.
        is_unique: bool,
        /// Access method (`btree`, etc.).
        method: Option<String>,
        /// Indexed columns summary.
        columns_summary: String,
    },
    /// Sequence row.
    Sequence {
        /// Sequence value type and increment summary.
        detail: String,
    },
    /// Function / procedure row.
    Function {
        /// Parameter and return type signature.
        signature: String,
    },
    /// Loading / error / empty placeholder row.
    Placeholder(PlaceholderKind),
}

/// Single flattened row rendered inside the virtualized `uniform_list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbTreeRow {
    /// Stable node identifier.
    pub key: DbNodeKey,
    /// Tree nesting depth (`0` for data sources).
    pub depth: u16,
    /// Primary display label.
    pub label: String,
    /// Whether the row displays an expand/collapse chevron.
    pub expandable: bool,
    /// Whether the row is currently expanded.
    pub expanded: bool,
    /// Node-specific rendering metadata.
    pub kind: DbTreeRowKind,
}

/// Stored state for a single configured data source inside [`DatabaseExplorerModel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataSourceEntry {
    /// Summary (config + status).
    pub summary: DataSourceSummary,
    /// Lazy schema list.
    pub schemas: LoadState<Vec<SchemaMeta>>,
}

/// Outcome of feeding a keystroke to [`DatabaseExplorerModel::handle_key`].
#[derive(Debug, Clone, PartialEq)]
pub enum DbTreeKeyOutcome {
    /// Key was consumed internally (selection, expand/collapse, filter edit).
    Consumed,
    /// Key triggered an async backend command.
    Command(Box<DatabaseCommand>),
    /// Key requested copying `text` to the clipboard (with `notice`).
    CopyText {
        /// Text to place in the system clipboard.
        text: String,
        /// Status bar confirmation notice.
        notice: String,
    },
    /// Key was ignored and may bubble to workspace shortcuts.
    Ignored,
}

/// Pure headless state machine for the `Database` & Schema Explorer panel (`KOVA-067`, `KOVA-107`).
#[derive(Debug, Clone, Default)]
pub struct DatabaseExplorerModel {
    sources: Vec<DataSourceEntry>,
    active_project: Option<String>,
    /// Optional active connection scope used inside dedicated Database Studio mode.
    focused_source: Option<DataSourceId>,
    project_selections: BTreeMap<String, DataSourceId>,
    discovered: Vec<DiscoveredDataSource>,
    expanded: HashSet<DbNodeKey>,
    selected: Option<DbNodeKey>,
    filter: TextInputState,
    filter_active: bool,
    visible_rows: Vec<DbTreeRow>,
}

impl DatabaseExplorerModel {
    /// Creates an empty [`DatabaseExplorerModel`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns all configured data sources (across all scopes).
    #[must_use]
    pub fn sources(&self) -> &[DataSourceEntry] {
        &self.sources
    }

    /// Returns the currently active `ProjectId` string used for profile filtering (`KOVA-107`).
    #[must_use]
    pub fn active_project(&self) -> Option<&str> {
        self.active_project.as_deref()
    }

    /// Returns all configured sources visible for the active project (global + exact active project).
    #[must_use]
    pub fn visible_sources(&self) -> Vec<&DataSourceEntry> {
        self.sources
            .iter()
            .filter(|entry| {
                entry
                    .summary
                    .config
                    .scope
                    .is_visible_for_project(self.active_project.as_deref())
            })
            .collect()
    }

    /// Scopes the explorer tree to a single entered data source (or clears the scope when `None`)
    /// and auto-expands the source plus its default schema & `Tables` category.
    pub fn set_focused_source(&mut self, source_id: Option<DataSourceId>) {
        self.focused_source.clone_from(&source_id);
        if let Some(id) = source_id {
            self.auto_expand_source(&id);
            self.selected = Some(DbNodeKey::DataSource(id));
        }
        self.rebuild_visible_rows();
    }

    /// Expands `source_id`, its preferred schema (`public` / first loaded schema), and `Tables`.
    fn auto_expand_source(&mut self, source_id: &DataSourceId) {
        self.expanded
            .insert(DbNodeKey::DataSource(source_id.clone()));
        let preferred_schema = self.source_entry(source_id).and_then(|entry| {
            let LoadState::Loaded(schemas) = &entry.schemas else {
                return None;
            };
            schemas
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case("public"))
                .or_else(|| schemas.first())
                .map(|s| s.name.clone())
        });
        if let Some(schema_name) = preferred_schema {
            self.expanded
                .insert(DbNodeKey::Schema(source_id.clone(), schema_name.clone()));
            self.expanded.insert(DbNodeKey::Category(
                source_id.clone(),
                schema_name,
                DbCategoryKind::Tables,
            ));
        }
    }

    /// Returns the first unloaded schema name for `source_id` (preferring `public`) so Database
    /// Studio can kick off automatic table discovery when entering a connection.
    #[must_use]
    pub fn preferred_unloaded_schema(&self, source_id: &DataSourceId) -> Option<String> {
        let entry = self.source_entry(source_id)?;
        let LoadState::Loaded(schemas) = &entry.schemas else {
            return None;
        };
        let target = schemas
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case("public"))
            .or_else(|| schemas.first())?;
        matches!(target.objects_state, LoadState::NotLoaded).then(|| target.name.clone())
    }

    /// Switches the active project context (`KOVA-107`).
    ///
    /// Switching worktrees within the same project (same `project_id`) is a no-op that
    /// preserves the current source and object selection. Switching to another project
    /// saves the outgoing project's selected source, filters visible profiles, and restores
    /// the incoming project's remembered source selection without copying credentials.
    pub fn set_active_project(&mut self, project_id: Option<&str>) {
        if self.active_project.as_deref() == project_id {
            return;
        }
        if let (Some(prev_pid), Some(sel)) = (&self.active_project, &self.selected) {
            self.project_selections
                .insert(prev_pid.clone(), sel.source_id().clone());
        }
        self.active_project = project_id.map(str::to_owned);
        self.selected = self.active_project.as_deref().and_then(|pid| {
            let remembered = self.project_selections.get(pid)?;
            let visible = self.sources.iter().any(|entry| {
                &entry.summary.config.id == remembered
                    && entry.summary.config.scope.is_visible_for_project(Some(pid))
            });
            visible.then(|| DbNodeKey::DataSource(remembered.clone()))
        });
        self.rebuild_visible_rows();
    }

    /// Records or clears the remembered data source selection for `project_id` (`KOVA-107`).
    pub fn set_project_selection(&mut self, project_id: &str, source_id: Option<DataSourceId>) {
        match source_id {
            Some(id) => {
                self.project_selections
                    .insert(project_id.to_owned(), id.clone());
                if self.active_project.as_deref() == Some(project_id)
                    && self.sources.iter().any(|entry| {
                        entry.summary.config.id == id
                            && entry
                                .summary
                                .config
                                .scope
                                .is_visible_for_project(Some(project_id))
                    })
                {
                    self.selected = Some(DbNodeKey::DataSource(id));
                    self.rebuild_visible_rows();
                }
            }
            None => {
                self.project_selections.remove(project_id);
            }
        }
    }

    /// Returns the remembered [`DataSourceId`] for `project_id`, if any.
    #[must_use]
    pub fn selected_source_for_project(&self, project_id: &str) -> Option<&DataSourceId> {
        self.project_selections.get(project_id)
    }

    /// Returns non-secret database profiles discovered for the active project (`KOVA-107`).
    #[must_use]
    pub fn discovered_sources(&self) -> &[DiscoveredDataSource] {
        &self.discovered
    }

    /// Replaces the list of non-secret discovered profiles shown in the explorer (`KOVA-107`).
    pub fn set_discovered_sources(&mut self, discovered: Vec<DiscoveredDataSource>) {
        self.discovered = discovered;
    }

    /// Promotes the discovered non-secret profile at `index` into saved sources and emits
    /// a [`DatabaseCommand::SaveDataSource`] with empty [`DataSourceSecrets`] (`KOVA-107`).
    pub fn save_discovered_source_command(&mut self, index: usize) -> Option<DatabaseCommand> {
        if index >= self.discovered.len() {
            return None;
        }
        let item = self.discovered.remove(index);
        let config = item.config;
        let source_id = config.id.clone();
        self.upsert_source(DataSourceSummary {
            config: config.clone(),
            status: ConnectionStatus::Disconnected,
        });
        self.select_key(DbNodeKey::DataSource(source_id));
        Some(DatabaseCommand::SaveDataSource {
            config,
            secrets: DataSourceSecrets::default(),
            is_edit: false,
        })
    }

    /// Looks up a configured data source summary by ID.
    #[must_use]
    pub fn source_config(&self, id: &DataSourceId) -> Option<&DataSourceConfig> {
        self.sources
            .iter()
            .find(|s| &s.summary.config.id == id)
            .map(|s| &s.summary.config)
    }

    /// Looks up a configured data source entry (summary + schemas) by ID (`KOVA-068`).
    #[must_use]
    pub fn source_entry(&self, id: &DataSourceId) -> Option<&DataSourceEntry> {
        self.sources.iter().find(|s| &s.summary.config.id == id)
    }

    /// Returns all loaded schemas for `id` (`KOVA-068`).
    #[must_use]
    pub fn schemas_for(&self, id: &DataSourceId) -> &[SchemaMeta] {
        self.source_entry(id)
            .and_then(|entry| match &entry.schemas {
                LoadState::Loaded(schemas) => Some(schemas.as_slice()),
                LoadState::NotLoaded | LoadState::Loading | LoadState::Error(_) => None,
            })
            .unwrap_or(&[])
    }

    /// Returns schema names available for `id`, falling back to `default_schema` (`KOVA-068`).
    #[must_use]
    pub fn schema_names(&self, id: &DataSourceId) -> Vec<String> {
        let loaded = self.schemas_for(id);
        if !loaded.is_empty() {
            return loaded.iter().map(|s| s.name.clone()).collect();
        }
        self.source_config(id)
            .and_then(|cfg| cfg.engine.default_schema().map(str::to_owned))
            .into_iter()
            .collect()
    }

    /// Looks up a data source's live connection status by ID.
    #[must_use]
    pub fn source_status(&self, id: &DataSourceId) -> Option<&ConnectionStatus> {
        self.sources
            .iter()
            .find(|s| &s.summary.config.id == id)
            .map(|s| &s.summary.status)
    }

    /// Number of visible sources and number currently connected for the active project.
    #[must_use]
    pub fn connection_counts(&self) -> (usize, usize) {
        let mut total = 0usize;
        let mut connected = 0usize;
        for entry in &self.sources {
            if !entry
                .summary
                .config
                .scope
                .is_visible_for_project(self.active_project.as_deref())
            {
                continue;
            }
            total += 1;
            if matches!(entry.summary.status, ConnectionStatus::Connected { .. }) {
                connected += 1;
            }
        }
        (connected, total)
    }

    /// Returns the flattened visible rows for O(1) `uniform_list` rendering.
    #[must_use]
    pub fn visible_rows(&self) -> &[DbTreeRow] {
        &self.visible_rows
    }

    /// Returns a slice of visible rows within `range`.
    #[must_use]
    pub fn visible_range(&self, range: Range<usize>) -> &[DbTreeRow] {
        let end = range.end.min(self.visible_rows.len());
        let start = range.start.min(end);
        &self.visible_rows[start..end]
    }

    /// Returns the currently selected node key, if any.
    #[must_use]
    pub const fn selected(&self) -> Option<&DbNodeKey> {
        self.selected.as_ref()
    }

    /// Returns the row index of the currently selected node in [`Self::visible_rows`].
    #[must_use]
    pub fn selected_index(&self) -> Option<usize> {
        let sel = self.selected.as_ref()?;
        self.visible_rows.iter().position(|r| &r.key == sel)
    }

    /// Selects a visible row by index and remembers the owning source for the active project.
    pub fn select_index(&mut self, index: usize) {
        if let Some(row) = self.visible_rows.get(index) {
            let key = row.key.clone();
            if let Some(pid) = &self.active_project {
                self.project_selections
                    .insert(pid.clone(), key.source_id().clone());
            }
            self.selected = Some(key);
        }
    }

    /// Selects a specific node key directly and remembers the owning source for the active project.
    pub fn select_key(&mut self, key: DbNodeKey) {
        if let Some(pid) = &self.active_project {
            self.project_selections
                .insert(pid.clone(), key.source_id().clone());
        }
        self.selected = Some(key);
    }

    /// Returns the inline filter state.
    #[must_use]
    pub const fn filter(&self) -> &TextInputState {
        &self.filter
    }

    /// Returns the current filter query string.
    #[must_use]
    pub fn filter_query(&self) -> &str {
        self.filter.text()
    }

    /// Returns `true` when the filter input owns keyboard focus inside the dock.
    #[must_use]
    pub const fn is_filter_active(&self) -> bool {
        self.filter_active
    }

    /// Activates or deactivates the inline filter input.
    pub fn set_filter_active(&mut self, active: bool) {
        self.filter_active = active;
    }

    /// Updates the filter text without destroying `self.expanded` and rebuilds visible rows.
    pub fn set_filter(&mut self, query: &str) {
        self.filter = TextInputState::new(query);
        self.rebuild_visible_rows();
    }

    /// Clears the filter text and restores the pre-filter expanded tree state.
    pub fn clear_filter(&mut self) {
        self.filter.clear();
        self.filter_active = false;
        self.rebuild_visible_rows();
    }

    /// Returns whether `key` is expanded in the non-filtered state.
    #[must_use]
    pub fn is_expanded(&self, key: &DbNodeKey) -> bool {
        self.expanded.contains(key)
    }

    /// Replaces the entire source list (preserving loaded metadata for unchanged IDs).
    pub fn set_sources(&mut self, summaries: Vec<DataSourceSummary>) {
        let mut next = Vec::with_capacity(summaries.len());
        for summary in summaries {
            let existing_schemas = self
                .sources
                .iter()
                .find(|s| s.summary.config.id == summary.config.id)
                .map_or(LoadState::NotLoaded, |s| s.schemas.clone());
            next.push(DataSourceEntry {
                summary,
                schemas: existing_schemas,
            });
        }
        self.sources = next;
        self.ensure_valid_selection();
        self.rebuild_visible_rows();
    }

    /// Upserts a single data source entry (used immediately on local `Save` or `Duplicate`).
    pub fn upsert_source(&mut self, summary: DataSourceSummary) {
        if let Some(existing) = self
            .sources
            .iter_mut()
            .find(|s| s.summary.config.id == summary.config.id)
        {
            existing.summary = summary;
        } else {
            let id = summary.config.id.clone();
            self.sources.push(DataSourceEntry {
                summary,
                schemas: LoadState::NotLoaded,
            });
            self.selected = Some(DbNodeKey::DataSource(id));
        }
        self.rebuild_visible_rows();
    }

    /// Removes a data source from the explorer model.
    pub fn remove_source(&mut self, id: &DataSourceId) {
        self.sources.retain(|s| &s.summary.config.id != id);
        self.expanded.retain(|k| k.source_id() != id);
        if self.selected.as_ref().is_some_and(|k| k.source_id() == id) {
            self.selected = None;
        }
        self.ensure_valid_selection();
        self.rebuild_visible_rows();
    }

    /// Applies an asynchronous [`DatabaseEvent`] emitted by the host backend.
    pub fn apply_event(&mut self, event: DatabaseEvent) {
        match event {
            DatabaseEvent::DataSourcesLoaded(summaries) => {
                self.set_sources(summaries);
                return;
            }
            DatabaseEvent::ConnectionStatusChanged { source_id, status } => {
                if let Some(source) = self.find_source_mut(&source_id) {
                    if matches!(status, ConnectionStatus::Disconnected) {
                        source.schemas = LoadState::NotLoaded;
                    }
                    source.summary.status = status;
                }
            }
            DatabaseEvent::SchemasLoaded { source_id, schemas } => {
                if let Some(source) = self.find_source_mut(&source_id) {
                    source.schemas = LoadState::Loaded(schemas);
                    if !matches!(source.summary.status, ConnectionStatus::Connected { .. }) {
                        source.summary.status = ConnectionStatus::Connected {
                            server_version: None,
                        };
                    }
                }
                if self.focused_source.as_ref() == Some(&source_id) {
                    self.auto_expand_source(&source_id);
                }
            }
            DatabaseEvent::SchemaObjectsLoaded {
                source_id,
                schema,
                objects,
            } => {
                if let Some(schema_meta) = self.find_schema_mut(&source_id, &schema) {
                    schema_meta.objects_state = LoadState::Loaded(objects);
                }
                if self.focused_source.as_ref() == Some(&source_id) {
                    self.expanded
                        .insert(DbNodeKey::Schema(source_id.clone(), schema.clone()));
                    self.expanded.insert(DbNodeKey::Category(
                        source_id,
                        schema,
                        DbCategoryKind::Tables,
                    ));
                }
            }
            DatabaseEvent::TableColumnsLoaded {
                source_id,
                schema,
                table,
                columns,
            } => {
                if let Some(schema_meta) = self.find_schema_mut(&source_id, &schema)
                    && let LoadState::Loaded(objects) = &mut schema_meta.objects_state
                {
                    if let Some(tbl) = objects.tables.iter_mut().find(|t| t.name == table) {
                        tbl.columns_state = LoadState::Loaded(columns);
                    } else if let Some(view) = objects.views.iter_mut().find(|v| v.name == table) {
                        view.columns_state = LoadState::Loaded(columns);
                    }
                }
            }
            DatabaseEvent::TestConnectionResult { .. }
            | DatabaseEvent::OpenQueryConsoleRequested { .. }
            | DatabaseEvent::TransactionStateChanged { .. }
            | DatabaseEvent::DdlGenerated { .. }
            | DatabaseEvent::DdlAgentReady { .. }
            | DatabaseEvent::DdlSentToAgentResult { .. }
            | DatabaseEvent::QueryStarted { .. }
            | DatabaseEvent::QuerySucceeded { .. }
            | DatabaseEvent::StatementExecuted { .. }
            | DatabaseEvent::QueryFailed { .. }
            | DatabaseEvent::QueryCancelled { .. }
            | DatabaseEvent::DmlBatchFinished { .. } => {
                return;
            }
        }
        self.rebuild_visible_rows();
    }

    /// Toggles expansion of `key`, triggering lazy introspection [`DatabaseCommand::Refresh`]
    /// when expanding an unloaded node.
    pub fn toggle_expand(&mut self, key: &DbNodeKey) -> Option<DatabaseCommand> {
        if self.expanded.contains(key) {
            self.expanded.remove(key);
            self.rebuild_visible_rows();
            None
        } else {
            self.expand_node(key)
        }
    }

    /// Expands `key`, returning a [`DatabaseCommand::Refresh`] if its children are [`LoadState::NotLoaded`].
    pub fn expand_node(&mut self, key: &DbNodeKey) -> Option<DatabaseCommand> {
        self.expanded.insert(key.clone());
        let cmd = self.ensure_loaded_for_node(key);
        self.rebuild_visible_rows();
        cmd
    }

    /// Collapses all expanded nodes below the `DataSource` level (keeping data source nodes intact).
    pub fn collapse_all(&mut self) {
        self.expanded.clear();
        self.rebuild_visible_rows();
    }

    /// Moves keyboard selection by `delta` (`+1` / `-1`), clamping at list boundaries.
    pub fn move_selection(&mut self, delta: isize) {
        let len = self.visible_rows.len();
        if len == 0 {
            self.selected = None;
            return;
        }
        let next = match self.selected_index() {
            Some(idx) => {
                if delta >= 0 {
                    idx.saturating_add(delta.unsigned_abs()).min(len - 1)
                } else {
                    idx.saturating_sub(delta.unsigned_abs())
                }
            }
            None => {
                if delta >= 0 {
                    0
                } else {
                    len - 1
                }
            }
        };
        self.selected = Some(self.visible_rows[next].key.clone());
    }

    /// Handles `→` key: expands a collapsed node (triggering lazy load) or moves to its first child.
    pub fn expand_or_descend(&mut self) -> Option<DatabaseCommand> {
        let idx = self.selected_index()?;
        let row = self.visible_rows.get(idx)?.clone();
        if !row.expandable {
            return None;
        }
        if !row.expanded {
            return self.expand_node(&row.key);
        }
        if let Some(child) = self.visible_rows.get(idx + 1)
            && child.depth > row.depth
        {
            self.selected = Some(child.key.clone());
        }
        None
    }

    /// Handles `←` key: collapses an expanded node or jumps selection to its parent node.
    pub fn collapse_or_ascend(&mut self) {
        let Some(idx) = self.selected_index() else {
            return;
        };
        let Some(row) = self.visible_rows.get(idx).cloned() else {
            return;
        };
        if row.expandable && row.expanded {
            self.expanded.remove(&row.key);
            self.rebuild_visible_rows();
            return;
        }
        if let Some(parent_key) = row.key.parent() {
            if self.visible_rows.iter().any(|r| r.key == parent_key) {
                self.selected = Some(parent_key);
                return;
            }
            if let Some(grandparent) = parent_key.parent()
                && self.visible_rows.iter().any(|r| r.key == grandparent)
            {
                self.selected = Some(grandparent);
            }
        }
    }

    /// Activates the selected node (`Enter` / double-click):
    /// - `Table` / `View`: emits `JumpToData { limit: 100 }`,
    /// - expandable node: toggles expansion (emitting `Refresh` if unloaded),
    /// - `Error` placeholder: retries loading parent.
    pub fn activate_selected(&mut self) -> Option<DatabaseCommand> {
        let key = self.selected.clone()?;
        self.activate_key(&key)
    }

    /// Activates an arbitrary node `key` (used for both keyboard `Enter` and mouse double-click).
    pub fn activate_key(&mut self, key: &DbNodeKey) -> Option<DatabaseCommand> {
        match key {
            DbNodeKey::Table(source_id, schema, table)
            | DbNodeKey::View(source_id, schema, table) => Some(DatabaseCommand::JumpToData {
                source_id: source_id.clone(),
                schema: (!schema.is_empty()).then(|| schema.clone()),
                table: table.clone(),
                limit: DB_JUMP_TO_DATA_LIMIT,
            }),
            DbNodeKey::DataSource(_) | DbNodeKey::Schema(..) | DbNodeKey::Category(..) => {
                self.toggle_expand(key)
            }
            DbNodeKey::Placeholder(parent, PlaceholderKind::Error(_)) => {
                self.refresh_commands_for_key(parent).into_iter().next()
            }
            _ => None,
        }
    }

    /// Returns refresh command(s) for the selected node, or all connected sources if nothing is selected.
    pub fn refresh_selected_or_all(&mut self) -> Vec<DatabaseCommand> {
        if let Some(key) = self.selected.clone() {
            return self.refresh_commands_for_key(&key);
        }
        let ids: Vec<DataSourceId> = self
            .sources
            .iter()
            .filter(|s| matches!(s.summary.status, ConnectionStatus::Connected { .. }))
            .map(|s| s.summary.config.id.clone())
            .collect();
        let target_ids = if ids.is_empty() {
            self.sources
                .iter()
                .map(|s| s.summary.config.id.clone())
                .collect()
        } else {
            ids
        };
        let mut commands = Vec::with_capacity(target_ids.len());
        for id in target_ids {
            self.mark_source_loading(&id);
            commands.push(DatabaseCommand::Refresh {
                source_id: id,
                scope: RefreshScope::Source,
            });
        }
        self.rebuild_visible_rows();
        commands
    }

    /// Builds a [`DatabaseCommand::Refresh`] for `key` and marks its load state as [`LoadState::Loading`].
    pub fn refresh_commands_for_key(&mut self, key: &DbNodeKey) -> Vec<DatabaseCommand> {
        let cmd = match key {
            DbNodeKey::DataSource(id) => {
                self.mark_source_loading(id);
                DatabaseCommand::Refresh {
                    source_id: id.clone(),
                    scope: RefreshScope::Source,
                }
            }
            DbNodeKey::Schema(id, schema)
            | DbNodeKey::Category(id, schema, _)
            | DbNodeKey::Index(id, schema, _)
            | DbNodeKey::Sequence(id, schema, _)
            | DbNodeKey::Function(id, schema, _) => {
                self.mark_schema_loading(id, schema);
                DatabaseCommand::Refresh {
                    source_id: id.clone(),
                    scope: RefreshScope::Schema(schema.clone()),
                }
            }
            DbNodeKey::Table(id, schema, table)
            | DbNodeKey::View(id, schema, table)
            | DbNodeKey::Column(id, schema, table, _) => {
                self.mark_table_loading(id, schema, table);
                DatabaseCommand::Refresh {
                    source_id: id.clone(),
                    scope: RefreshScope::Table {
                        schema: schema.clone(),
                        table: table.clone(),
                    },
                }
            }
            DbNodeKey::Placeholder(parent, _) => {
                return self.refresh_commands_for_key(parent);
            }
        };
        self.rebuild_visible_rows();
        vec![cmd]
    }

    /// Formats the qualified or simple name to copy for `key` using its engine's dialect quoting.
    #[must_use]
    pub fn copy_name_for_key(&self, key: &DbNodeKey) -> Option<String> {
        let engine = self
            .source_config(key.source_id())
            .map_or(DbEngine::PostgreSql, |cfg| cfg.engine);
        match key {
            DbNodeKey::Table(_, schema, name) | DbNodeKey::View(_, schema, name) => {
                Some(engine.format_qualified_name(Some(schema), name))
            }
            DbNodeKey::Column(_, _, _, name)
            | DbNodeKey::Index(_, _, name)
            | DbNodeKey::Sequence(_, _, name)
            | DbNodeKey::Function(_, _, name)
            | DbNodeKey::Schema(_, name) => Some(name.clone()),
            DbNodeKey::DataSource(id) => {
                self.source_config(id).map(DataSourceConfig::effective_name)
            }
            DbNodeKey::Category(..) | DbNodeKey::Placeholder(..) => None,
        }
    }

    /// Builds an `OpenQueryConsole` command for the selected node (or first source).
    #[must_use]
    pub fn open_console_command(&self) -> Option<DatabaseCommand> {
        if let Some(key) = &self.selected {
            let source_id = key.source_id().clone();
            let default_schema = key.schema_name().map(str::to_owned).or_else(|| {
                self.source_config(&source_id)
                    .and_then(|cfg| cfg.engine.default_schema().map(str::to_owned))
            });
            return Some(DatabaseCommand::OpenQueryConsole {
                source_id,
                default_schema,
            });
        }
        self.sources
            .first()
            .map(|entry| DatabaseCommand::OpenQueryConsole {
                source_id: entry.summary.config.id.clone(),
                default_schema: entry
                    .summary
                    .config
                    .engine
                    .default_schema()
                    .map(str::to_owned),
            })
    }

    /// Builds a `GenerateDdl` command for `key` if it targets a DDL-able database object.
    #[must_use]
    pub fn generate_ddl_for_key(&self, key: &DbNodeKey) -> Option<DatabaseCommand> {
        let (object_kind, schema, name) = match key {
            DbNodeKey::Table(_, schema, name) => (DbObjectKind::Table, schema, name),
            DbNodeKey::View(_, schema, name) => (DbObjectKind::View, schema, name),
            DbNodeKey::Index(_, schema, name) => (DbObjectKind::Index, schema, name),
            DbNodeKey::Sequence(_, schema, name) => (DbObjectKind::Sequence, schema, name),
            DbNodeKey::Function(_, schema, name) => (DbObjectKind::Function, schema, name),
            _ => return None,
        };
        Some(DatabaseCommand::GenerateDdl {
            source_id: key.source_id().clone(),
            object_kind,
            schema: (!schema.is_empty()).then(|| schema.clone()),
            name: name.clone(),
        })
    }

    /// Builds a [`DatabaseCommand::SendDdlToAgent`] command for the currently selected
    /// schema, table, view, index, sequence, or function (`KOVA-107`).
    ///
    /// Captures both `project_id` and `worktree_id` at invocation time so async DDL
    /// generation always routes to the worktree where the user triggered the action.
    #[must_use]
    pub fn send_ddl_to_agent_for_selected(
        &self,
        project_id: ProjectId,
        worktree_id: WorktreeId,
    ) -> Option<DatabaseCommand> {
        let sel = self.selected.as_ref()?;
        self.send_ddl_to_agent_for_key(sel, project_id, worktree_id)
    }

    /// Builds a [`DatabaseCommand::SendDdlToAgent`] command for `key` if it targets a
    /// schema or DDL-able database object (`KOVA-107`).
    #[must_use]
    pub fn send_ddl_to_agent_for_key(
        &self,
        key: &DbNodeKey,
        project_id: ProjectId,
        worktree_id: WorktreeId,
    ) -> Option<DatabaseCommand> {
        let (object_kind, schema, name) = match key {
            DbNodeKey::Schema(_, schema) => {
                (DbObjectKind::Schema, Some(schema.clone()), schema.clone())
            }
            DbNodeKey::Table(_, schema, name) => (
                DbObjectKind::Table,
                (!schema.is_empty()).then(|| schema.clone()),
                name.clone(),
            ),
            DbNodeKey::View(_, schema, name) => (
                DbObjectKind::View,
                (!schema.is_empty()).then(|| schema.clone()),
                name.clone(),
            ),
            DbNodeKey::Index(_, schema, name) => (
                DbObjectKind::Index,
                (!schema.is_empty()).then(|| schema.clone()),
                name.clone(),
            ),
            DbNodeKey::Sequence(_, schema, name) => (
                DbObjectKind::Sequence,
                (!schema.is_empty()).then(|| schema.clone()),
                name.clone(),
            ),
            DbNodeKey::Function(_, schema, name) => (
                DbObjectKind::Function,
                (!schema.is_empty()).then(|| schema.clone()),
                name.clone(),
            ),
            DbNodeKey::Column(_, schema, table, _) => (
                DbObjectKind::Table,
                (!schema.is_empty()).then(|| schema.clone()),
                table.clone(),
            ),
            DbNodeKey::DataSource(_) | DbNodeKey::Category(..) | DbNodeKey::Placeholder(..) => {
                return None;
            }
        };
        Some(DatabaseCommand::SendDdlToAgent {
            source_id: key.source_id().clone(),
            object_kind,
            schema,
            name,
            project_id,
            worktree_id,
        })
    }

    /// Returns `true` when the currently selected node supports `"Send DDL to Agent"`.
    #[must_use]
    pub fn can_send_ddl_for_selected(&self) -> bool {
        matches!(
            self.selected,
            Some(
                DbNodeKey::Schema(..)
                    | DbNodeKey::Table(..)
                    | DbNodeKey::View(..)
                    | DbNodeKey::Index(..)
                    | DbNodeKey::Sequence(..)
                    | DbNodeKey::Function(..)
                    | DbNodeKey::Column(..)
            )
        )
    }

    /// Handles a GPUI keystroke while the Database panel owns focus.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> DbTreeKeyOutcome {
        let mods = &keystroke.modifiers;
        let key = keystroke.key.as_str();

        if self.filter_active {
            return self.handle_filter_key(keystroke);
        }

        // Refresh (`F5`, `Cmd+R` on macOS, `Ctrl+R` on Linux/Windows).
        let refresh_shortcut = (key == "f5" && !mods.platform && !mods.control && !mods.alt)
            || (key == "r" && !mods.alt && !mods.shift && (mods.platform || mods.control));
        if refresh_shortcut {
            if let Some(cmd) = self.refresh_selected_or_all().into_iter().next() {
                return DbTreeKeyOutcome::Command(Box::new(cmd));
            }
            return DbTreeKeyOutcome::Consumed;
        }

        // Generate DDL (`Cmd+Alt+G` / `Ctrl+Alt+G`).
        if key == "g" && mods.alt && !mods.shift && (mods.platform || mods.control) {
            if let Some(sel) = self.selected.as_ref()
                && let Some(cmd) = self.generate_ddl_for_key(sel)
            {
                return DbTreeKeyOutcome::Command(Box::new(cmd));
            }
            return DbTreeKeyOutcome::Ignored;
        }

        // Open Query Console (`Cmd+Shift+F10` / `Ctrl+Shift+F10`).
        if key == "f10" && mods.shift && !mods.alt && (mods.platform || mods.control) {
            if let Some(cmd) = self.open_console_command() {
                return DbTreeKeyOutcome::Command(Box::new(cmd));
            }
            return DbTreeKeyOutcome::Ignored;
        }

        // Copy Qualified Name (`Cmd+C` / `Ctrl+C`).
        if key == "c" && !mods.alt && !mods.shift && (mods.platform || mods.control) {
            if let Some(sel) = self.selected.as_ref()
                && let Some(text) = self.copy_name_for_key(sel)
            {
                return DbTreeKeyOutcome::CopyText {
                    notice: format!("Copied: {text}"),
                    text,
                };
            }
            return DbTreeKeyOutcome::Ignored;
        }

        if mods.platform || mods.control || mods.alt {
            return DbTreeKeyOutcome::Ignored;
        }

        if key == "/" || keystroke.key_char.as_deref() == Some("/") {
            self.filter_active = true;
            return DbTreeKeyOutcome::Consumed;
        }

        match key {
            "up" => {
                self.move_selection(-1);
                DbTreeKeyOutcome::Consumed
            }
            "down" => {
                self.move_selection(1);
                DbTreeKeyOutcome::Consumed
            }
            "right" => match self.expand_or_descend() {
                Some(cmd) => DbTreeKeyOutcome::Command(Box::new(cmd)),
                None => DbTreeKeyOutcome::Consumed,
            },
            "left" => {
                self.collapse_or_ascend();
                DbTreeKeyOutcome::Consumed
            }
            "space" => {
                if let Some(key) = self.selected.clone() {
                    if let Some(cmd) = self.toggle_expand(&key) {
                        return DbTreeKeyOutcome::Command(Box::new(cmd));
                    }
                    return DbTreeKeyOutcome::Consumed;
                }
                DbTreeKeyOutcome::Ignored
            }
            "enter" => match self.activate_selected() {
                Some(cmd) => DbTreeKeyOutcome::Command(Box::new(cmd)),
                None => DbTreeKeyOutcome::Consumed,
            },
            "f4" => {
                if let Some(
                    DbNodeKey::Table(source_id, schema, table)
                    | DbNodeKey::View(source_id, schema, table),
                ) = self.selected.clone()
                {
                    return DbTreeKeyOutcome::Command(Box::new(DatabaseCommand::JumpToData {
                        source_id,
                        schema: (!schema.is_empty()).then_some(schema),
                        table,
                        limit: DB_JUMP_TO_DATA_LIMIT,
                    }));
                }
                DbTreeKeyOutcome::Ignored
            }
            "escape" if !self.filter.text().is_empty() => {
                self.clear_filter();
                DbTreeKeyOutcome::Consumed
            }
            _ => DbTreeKeyOutcome::Ignored,
        }
    }

    fn handle_filter_key(&mut self, keystroke: &Keystroke) -> DbTreeKeyOutcome {
        let mods = &keystroke.modifiers;
        let key = keystroke.key.as_str();

        if key == "escape" && !mods.platform && !mods.control && !mods.alt {
            self.clear_filter();
            return DbTreeKeyOutcome::Consumed;
        }
        if key == "enter" && !mods.platform && !mods.control && !mods.alt {
            self.filter_active = false;
            return match self.activate_selected() {
                Some(cmd) => DbTreeKeyOutcome::Command(Box::new(cmd)),
                None => DbTreeKeyOutcome::Consumed,
            };
        }
        if key == "down" && !mods.platform && !mods.control && !mods.alt {
            self.move_selection(1);
            return DbTreeKeyOutcome::Consumed;
        }
        if key == "up" && !mods.platform && !mods.control && !mods.alt {
            self.move_selection(-1);
            return DbTreeKeyOutcome::Consumed;
        }
        if key == "backspace" && (mods.platform || mods.control) && !mods.alt {
            if !self.filter.text().is_empty() {
                self.filter.clear();
                self.rebuild_visible_rows();
            }
            return DbTreeKeyOutcome::Consumed;
        }
        if mods.platform || mods.control {
            return DbTreeKeyOutcome::Ignored;
        }
        if !mods.alt
            && matches!(
                key,
                "backspace" | "delete" | "left" | "right" | "home" | "end"
            )
        {
            if self.filter.handle_named_key(key) == TextInputEvent::Edited {
                self.rebuild_visible_rows();
            }
            return DbTreeKeyOutcome::Consumed;
        }

        let is_character_key = key.chars().count() == 1 || key == "space";
        if (!mods.alt || is_character_key)
            && let Some(text) = keystroke.key_char.as_deref()
            && !text.is_empty()
            && !text
                .chars()
                .any(|ch| ch.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&ch))
        {
            if self.filter.insert(text) == TextInputEvent::Edited {
                self.rebuild_visible_rows();
            }
            return DbTreeKeyOutcome::Consumed;
        }
        if !mods.alt && key == "space" && self.filter.insert(" ") == TextInputEvent::Edited {
            self.rebuild_visible_rows();
            return DbTreeKeyOutcome::Consumed;
        }
        DbTreeKeyOutcome::Consumed
    }

    fn ensure_loaded_for_node(&mut self, key: &DbNodeKey) -> Option<DatabaseCommand> {
        match key {
            DbNodeKey::DataSource(id) => {
                let source = self.find_source_mut(id)?;
                if matches!(source.schemas, LoadState::NotLoaded | LoadState::Error(_)) {
                    source.schemas = LoadState::Loading;
                    return Some(DatabaseCommand::Refresh {
                        source_id: id.clone(),
                        scope: RefreshScope::Source,
                    });
                }
                None
            }
            DbNodeKey::Schema(id, schema) | DbNodeKey::Category(id, schema, _) => {
                let schema_meta = self.find_schema_mut(id, schema)?;
                if matches!(
                    schema_meta.objects_state,
                    LoadState::NotLoaded | LoadState::Error(_)
                ) {
                    schema_meta.objects_state = LoadState::Loading;
                    return Some(DatabaseCommand::Refresh {
                        source_id: id.clone(),
                        scope: RefreshScope::Schema(schema.clone()),
                    });
                }
                None
            }
            DbNodeKey::Table(id, schema, table) => {
                let schema_meta = self.find_schema_mut(id, schema)?;
                let LoadState::Loaded(objects) = &mut schema_meta.objects_state else {
                    return None;
                };
                let tbl = objects.tables.iter_mut().find(|t| &t.name == table)?;
                if matches!(
                    tbl.columns_state,
                    LoadState::NotLoaded | LoadState::Error(_)
                ) {
                    tbl.columns_state = LoadState::Loading;
                    return Some(DatabaseCommand::Refresh {
                        source_id: id.clone(),
                        scope: RefreshScope::Table {
                            schema: schema.clone(),
                            table: table.clone(),
                        },
                    });
                }
                None
            }
            DbNodeKey::View(id, schema, view) => {
                let schema_meta = self.find_schema_mut(id, schema)?;
                let LoadState::Loaded(objects) = &mut schema_meta.objects_state else {
                    return None;
                };
                let v = objects.views.iter_mut().find(|v| &v.name == view)?;
                if matches!(v.columns_state, LoadState::NotLoaded | LoadState::Error(_)) {
                    v.columns_state = LoadState::Loading;
                    return Some(DatabaseCommand::Refresh {
                        source_id: id.clone(),
                        scope: RefreshScope::Table {
                            schema: schema.clone(),
                            table: view.clone(),
                        },
                    });
                }
                None
            }
            _ => None,
        }
    }

    fn mark_source_loading(&mut self, id: &DataSourceId) {
        if let Some(source) = self.find_source_mut(id) {
            source.schemas = LoadState::Loading;
            if matches!(source.summary.status, ConnectionStatus::Disconnected) {
                source.summary.status = ConnectionStatus::Connecting;
            }
        }
    }

    fn mark_schema_loading(&mut self, id: &DataSourceId, schema: &str) {
        if let Some(schema_meta) = self.find_schema_mut(id, schema) {
            schema_meta.objects_state = LoadState::Loading;
        }
    }

    fn mark_table_loading(&mut self, id: &DataSourceId, schema: &str, table: &str) {
        if let Some(schema_meta) = self.find_schema_mut(id, schema)
            && let LoadState::Loaded(objects) = &mut schema_meta.objects_state
        {
            if let Some(tbl) = objects.tables.iter_mut().find(|t| t.name == table) {
                tbl.columns_state = LoadState::Loading;
            } else if let Some(view) = objects.views.iter_mut().find(|v| v.name == table) {
                view.columns_state = LoadState::Loading;
            }
        }
    }

    fn find_source_mut(&mut self, id: &DataSourceId) -> Option<&mut DataSourceEntry> {
        self.sources.iter_mut().find(|s| &s.summary.config.id == id)
    }

    fn find_schema_mut(&mut self, id: &DataSourceId, schema: &str) -> Option<&mut SchemaMeta> {
        let source = self.find_source_mut(id)?;
        let LoadState::Loaded(schemas) = &mut source.schemas else {
            return None;
        };
        schemas.iter_mut().find(|s| s.name == schema)
    }

    fn ensure_valid_selection(&mut self) {
        let active_project = self.active_project.as_deref();
        if let Some(sel) = &self.selected {
            let id = sel.source_id();
            if self.sources.iter().any(|s| {
                &s.summary.config.id == id
                    && s.summary
                        .config
                        .scope
                        .is_visible_for_project(active_project)
            }) {
                return;
            }
        }
        self.selected = self
            .sources
            .iter()
            .find(|s| {
                s.summary
                    .config
                    .scope
                    .is_visible_for_project(active_project)
            })
            .map(|s| DbNodeKey::DataSource(s.summary.config.id.clone()));
    }

    fn rebuild_visible_rows(&mut self) {
        let needle = self.filter.text().trim().to_lowercase();
        let filtering = !needle.is_empty();
        let active_project = self.active_project.as_deref();
        let mut rows = Vec::new();

        for entry in &self.sources {
            if let Some(focused_id) = &self.focused_source
                && &entry.summary.config.id != focused_id
            {
                continue;
            }
            if !entry
                .summary
                .config
                .scope
                .is_visible_for_project(active_project)
            {
                continue;
            }
            let id = &entry.summary.config.id;
            let ds_key = DbNodeKey::DataSource(id.clone());
            let ds_label = entry.summary.config.effective_name();
            let ds_matches = filtering && contains_ci(&ds_label, &needle);

            if filtering {
                let mut child_rows = Vec::new();
                if let LoadState::Loaded(schemas) = &entry.schemas {
                    for schema in schemas {
                        append_filtered_schema_rows(
                            id,
                            entry.summary.config.engine,
                            schema,
                            &needle,
                            ds_matches,
                            &mut child_rows,
                        );
                    }
                }
                if ds_matches || !child_rows.is_empty() {
                    let expanded = !child_rows.is_empty();
                    rows.push(DbTreeRow {
                        key: ds_key,
                        depth: 0,
                        label: ds_label,
                        expandable: true,
                        expanded,
                        kind: data_source_row_kind(&entry.summary),
                    });
                    rows.extend(child_rows);
                }
                continue;
            }

            let ds_expanded = self.expanded.contains(&ds_key);
            rows.push(DbTreeRow {
                key: ds_key.clone(),
                depth: 0,
                label: ds_label,
                expandable: true,
                expanded: ds_expanded,
                kind: data_source_row_kind(&entry.summary),
            });

            if !ds_expanded {
                continue;
            }

            match &entry.schemas {
                LoadState::NotLoaded => {}
                LoadState::Loading => {
                    rows.push(placeholder_row(ds_key, 1, PlaceholderKind::Loading));
                }
                LoadState::Error(err) => {
                    rows.push(placeholder_row(
                        ds_key,
                        1,
                        PlaceholderKind::Error(err.clone()),
                    ));
                }
                LoadState::Loaded(schemas) if schemas.is_empty() => {
                    rows.push(placeholder_row(ds_key, 1, PlaceholderKind::Empty));
                }
                LoadState::Loaded(schemas) => {
                    for schema in schemas {
                        append_expanded_schema_rows(
                            id,
                            entry.summary.config.engine,
                            schema,
                            &self.expanded,
                            &mut rows,
                        );
                    }
                }
            }
        }

        self.visible_rows = rows;
        if let Some(sel) = &self.selected
            && !self.visible_rows.iter().any(|r| &r.key == sel)
        {
            self.selected = self.visible_rows.first().map(|r| r.key.clone());
        } else if self.selected.is_none() {
            self.selected = self.visible_rows.first().map(|r| r.key.clone());
        }
    }
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    haystack.to_lowercase().contains(needle_lower)
}

fn data_source_row_kind(summary: &DataSourceSummary) -> DbTreeRowKind {
    let server_version = match &summary.status {
        ConnectionStatus::Connected { server_version } => server_version.clone(),
        _ => None,
    };
    DbTreeRowKind::DataSource {
        engine: summary.config.engine,
        status: summary.status.clone(),
        environment: summary.config.environment,
        read_only: summary.config.effective_read_only(),
        server_version,
    }
}

fn placeholder_row(parent: DbNodeKey, depth: u16, kind: PlaceholderKind) -> DbTreeRow {
    let label = match &kind {
        PlaceholderKind::Loading => "Loading metadata…".to_owned(),
        PlaceholderKind::Error(err) => format!("Error: {err}"),
        PlaceholderKind::Empty => "(empty)".to_owned(),
    };
    DbTreeRow {
        key: DbNodeKey::Placeholder(Box::new(parent), kind.clone()),
        depth,
        label,
        expandable: false,
        expanded: false,
        kind: DbTreeRowKind::Placeholder(kind),
    }
}

fn append_expanded_schema_rows(
    id: &DataSourceId,
    engine: DbEngine,
    schema: &SchemaMeta,
    expanded: &HashSet<DbNodeKey>,
    out: &mut Vec<DbTreeRow>,
) {
    let schema_key = DbNodeKey::Schema(id.clone(), schema.name.clone());
    let is_expanded = expanded.contains(&schema_key);
    out.push(DbTreeRow {
        key: schema_key.clone(),
        depth: 1,
        label: schema.name.clone(),
        expandable: true,
        expanded: is_expanded,
        kind: DbTreeRowKind::Schema {
            loading: matches!(schema.objects_state, LoadState::Loading),
        },
    });
    if !is_expanded {
        return;
    }

    match &schema.objects_state {
        LoadState::NotLoaded => {}
        LoadState::Loading => out.push(placeholder_row(schema_key, 2, PlaceholderKind::Loading)),
        LoadState::Error(err) => {
            out.push(placeholder_row(
                schema_key,
                2,
                PlaceholderKind::Error(err.clone()),
            ));
        }
        LoadState::Loaded(objects) => {
            for &cat in DbCategoryKind::categories_for_engine(engine) {
                append_expanded_category_rows(
                    id,
                    engine,
                    &schema.name,
                    cat,
                    objects,
                    expanded,
                    out,
                );
            }
        }
    }
}

fn append_expanded_category_rows(
    id: &DataSourceId,
    engine: DbEngine,
    schema_name: &str,
    cat: DbCategoryKind,
    objects: &SchemaObjects,
    expanded: &HashSet<DbNodeKey>,
    out: &mut Vec<DbTreeRow>,
) {
    let count = category_count(cat, objects);
    let cat_key = DbNodeKey::Category(id.clone(), schema_name.to_owned(), cat);
    let is_expanded = expanded.contains(&cat_key);
    out.push(DbTreeRow {
        key: cat_key,
        depth: 2,
        label: cat.title_for_engine(engine).to_owned(),
        expandable: count > 0,
        expanded: is_expanded && count > 0,
        kind: DbTreeRowKind::Category {
            kind: cat,
            count: Some(count),
        },
    });
    if !is_expanded || count == 0 {
        return;
    }

    match cat {
        DbCategoryKind::Tables => {
            for table in &objects.tables {
                let table_key =
                    DbNodeKey::Table(id.clone(), schema_name.to_owned(), table.name.clone());
                let tbl_expanded = expanded.contains(&table_key);
                out.push(DbTreeRow {
                    key: table_key.clone(),
                    depth: 3,
                    label: table.name.clone(),
                    expandable: true,
                    expanded: tbl_expanded,
                    kind: DbTreeRowKind::Table {
                        estimated_rows: table.estimated_rows,
                    },
                });
                if tbl_expanded {
                    append_columns_state(
                        id,
                        schema_name,
                        &table.name,
                        table_key,
                        &table.columns_state,
                        out,
                    );
                }
            }
        }
        DbCategoryKind::Views => {
            for view in &objects.views {
                let view_key =
                    DbNodeKey::View(id.clone(), schema_name.to_owned(), view.name.clone());
                let view_expanded = expanded.contains(&view_key);
                out.push(DbTreeRow {
                    key: view_key.clone(),
                    depth: 3,
                    label: view.name.clone(),
                    expandable: true,
                    expanded: view_expanded,
                    kind: DbTreeRowKind::View,
                });
                if view_expanded {
                    append_columns_state(
                        id,
                        schema_name,
                        &view.name,
                        view_key,
                        &view.columns_state,
                        out,
                    );
                }
            }
        }
        DbCategoryKind::Indexes => {
            for idx in &objects.indexes {
                out.push(index_row(id, schema_name, idx));
            }
        }
        DbCategoryKind::Sequences => {
            for seq in &objects.sequences {
                out.push(sequence_row(id, schema_name, seq));
            }
        }
        DbCategoryKind::Functions => {
            for func in &objects.functions {
                out.push(function_row(id, schema_name, func));
            }
        }
    }
}

fn append_columns_state(
    id: &DataSourceId,
    schema_name: &str,
    table_name: &str,
    parent_key: DbNodeKey,
    state: &LoadState<Vec<ColumnMeta>>,
    out: &mut Vec<DbTreeRow>,
) {
    match state {
        LoadState::NotLoaded => {}
        LoadState::Loading => out.push(placeholder_row(parent_key, 4, PlaceholderKind::Loading)),
        LoadState::Error(err) => {
            out.push(placeholder_row(
                parent_key,
                4,
                PlaceholderKind::Error(err.clone()),
            ));
        }
        LoadState::Loaded(cols) if cols.is_empty() => {
            out.push(placeholder_row(parent_key, 4, PlaceholderKind::Empty));
        }
        LoadState::Loaded(cols) => {
            for col in cols {
                out.push(column_row(id, schema_name, table_name, col));
            }
        }
    }
}

fn append_filtered_schema_rows(
    id: &DataSourceId,
    engine: DbEngine,
    schema: &SchemaMeta,
    needle: &str,
    force_include_children: bool,
    out: &mut Vec<DbTreeRow>,
) {
    let schema_matches = force_include_children || contains_ci(&schema.name, needle);
    let mut cat_rows = Vec::new();
    if let LoadState::Loaded(objects) = &schema.objects_state {
        for &cat in DbCategoryKind::categories_for_engine(engine) {
            append_filtered_category_rows(
                id,
                engine,
                &schema.name,
                cat,
                objects,
                needle,
                schema_matches,
                &mut cat_rows,
            );
        }
    }

    if schema_matches || !cat_rows.is_empty() {
        out.push(DbTreeRow {
            key: DbNodeKey::Schema(id.clone(), schema.name.clone()),
            depth: 1,
            label: schema.name.clone(),
            expandable: true,
            expanded: !cat_rows.is_empty(),
            kind: DbTreeRowKind::Schema {
                loading: matches!(schema.objects_state, LoadState::Loading),
            },
        });
        out.extend(cat_rows);
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal tree filter helper passes source, engine, schema, category, and output accumulator"
)]
fn append_filtered_category_rows(
    id: &DataSourceId,
    engine: DbEngine,
    schema_name: &str,
    cat: DbCategoryKind,
    objects: &SchemaObjects,
    needle: &str,
    force_include: bool,
    out: &mut Vec<DbTreeRow>,
) {
    let title = cat.title_for_engine(engine);
    let cat_matches = force_include || contains_ci(title, needle);
    let mut item_rows = Vec::new();

    match cat {
        DbCategoryKind::Tables => {
            for table in &objects.tables {
                append_filtered_table_rows(
                    id,
                    schema_name,
                    table,
                    needle,
                    cat_matches,
                    &mut item_rows,
                );
            }
        }
        DbCategoryKind::Views => {
            for view in &objects.views {
                append_filtered_view_rows(
                    id,
                    schema_name,
                    view,
                    needle,
                    cat_matches,
                    &mut item_rows,
                );
            }
        }
        DbCategoryKind::Indexes => {
            for idx in &objects.indexes {
                if cat_matches || contains_ci(&idx.name, needle) {
                    item_rows.push(index_row(id, schema_name, idx));
                }
            }
        }
        DbCategoryKind::Sequences => {
            for seq in &objects.sequences {
                if cat_matches || contains_ci(&seq.name, needle) {
                    item_rows.push(sequence_row(id, schema_name, seq));
                }
            }
        }
        DbCategoryKind::Functions => {
            for func in &objects.functions {
                if cat_matches || contains_ci(&func.name, needle) {
                    item_rows.push(function_row(id, schema_name, func));
                }
            }
        }
    }

    if !item_rows.is_empty() {
        let count = category_count(cat, objects);
        out.push(DbTreeRow {
            key: DbNodeKey::Category(id.clone(), schema_name.to_owned(), cat),
            depth: 2,
            label: title.to_owned(),
            expandable: count > 0,
            expanded: true,
            kind: DbTreeRowKind::Category {
                kind: cat,
                count: Some(count),
            },
        });
        out.extend(item_rows);
    }
}

fn append_filtered_table_rows(
    id: &DataSourceId,
    schema_name: &str,
    table: &TableMeta,
    needle: &str,
    force_include: bool,
    out: &mut Vec<DbTreeRow>,
) {
    let table_matches = force_include || contains_ci(&table.name, needle);
    let mut col_rows = Vec::new();
    if let LoadState::Loaded(cols) = &table.columns_state {
        for col in cols {
            if table_matches || contains_ci(&col.name, needle) {
                col_rows.push(column_row(id, schema_name, &table.name, col));
            }
        }
    }
    if table_matches || !col_rows.is_empty() {
        out.push(DbTreeRow {
            key: DbNodeKey::Table(id.clone(), schema_name.to_owned(), table.name.clone()),
            depth: 3,
            label: table.name.clone(),
            expandable: true,
            expanded: !col_rows.is_empty(),
            kind: DbTreeRowKind::Table {
                estimated_rows: table.estimated_rows,
            },
        });
        out.extend(col_rows);
    }
}

fn append_filtered_view_rows(
    id: &DataSourceId,
    schema_name: &str,
    view: &ViewMeta,
    needle: &str,
    force_include: bool,
    out: &mut Vec<DbTreeRow>,
) {
    let view_matches = force_include || contains_ci(&view.name, needle);
    let mut col_rows = Vec::new();
    if let LoadState::Loaded(cols) = &view.columns_state {
        for col in cols {
            if view_matches || contains_ci(&col.name, needle) {
                col_rows.push(column_row(id, schema_name, &view.name, col));
            }
        }
    }
    if view_matches || !col_rows.is_empty() {
        out.push(DbTreeRow {
            key: DbNodeKey::View(id.clone(), schema_name.to_owned(), view.name.clone()),
            depth: 3,
            label: view.name.clone(),
            expandable: true,
            expanded: !col_rows.is_empty(),
            kind: DbTreeRowKind::View,
        });
        out.extend(col_rows);
    }
}

fn category_count(cat: DbCategoryKind, objects: &SchemaObjects) -> usize {
    match cat {
        DbCategoryKind::Tables => objects.tables.len(),
        DbCategoryKind::Views => objects.views.len(),
        DbCategoryKind::Indexes => objects.indexes.len(),
        DbCategoryKind::Sequences => objects.sequences.len(),
        DbCategoryKind::Functions => objects.functions.len(),
    }
}

fn column_row(id: &DataSourceId, schema: &str, table: &str, col: &ColumnMeta) -> DbTreeRow {
    DbTreeRow {
        key: DbNodeKey::Column(
            id.clone(),
            schema.to_owned(),
            table.to_owned(),
            col.name.clone(),
        ),
        depth: 4,
        label: col.name.clone(),
        expandable: false,
        expanded: false,
        kind: DbTreeRowKind::Column {
            data_type: col.data_type.clone(),
            nullable: col.nullable,
            is_primary_key: col.is_primary_key,
            foreign_key: col.foreign_key.clone(),
            default_expr: col.default_expr.clone(),
        },
    }
}

fn index_row(id: &DataSourceId, schema: &str, idx: &IndexMeta) -> DbTreeRow {
    DbTreeRow {
        key: DbNodeKey::Index(id.clone(), schema.to_owned(), idx.name.clone()),
        depth: 3,
        label: idx.name.clone(),
        expandable: false,
        expanded: false,
        kind: DbTreeRowKind::Index {
            is_unique: idx.is_unique,
            method: idx.method.clone(),
            columns_summary: format!("({})", idx.columns.join(", ")),
        },
    }
}

fn sequence_row(id: &DataSourceId, schema: &str, seq: &SequenceMeta) -> DbTreeRow {
    let sign = if seq.increment_by >= 0 { "+" } else { "" };
    DbTreeRow {
        key: DbNodeKey::Sequence(id.clone(), schema.to_owned(), seq.name.clone()),
        depth: 3,
        label: seq.name.clone(),
        expandable: false,
        expanded: false,
        kind: DbTreeRowKind::Sequence {
            detail: format!("{} ({sign}{})", seq.data_type, seq.increment_by),
        },
    }
}

fn function_row(id: &DataSourceId, schema: &str, func: &FunctionMeta) -> DbTreeRow {
    let signature = if func.is_procedure {
        format!("({})", func.args_signature)
    } else {
        format!("({}) → {}", func.args_signature, func.return_type)
    };
    DbTreeRow {
        key: DbNodeKey::Function(id.clone(), schema.to_owned(), func.name.clone()),
        depth: 3,
        label: func.name.clone(),
        expandable: false,
        expanded: false,
        kind: DbTreeRowKind::Function { signature },
    }
}

fn format_row_count(rows: u64) -> String {
    if rows >= 1_000_000 {
        format!("~{:.1}M rows", rows_to_f64(rows) / 1_000_000.0)
    } else if rows >= 1_000 {
        format!("~{:.1}k rows", rows_to_f64(rows) / 1_000.0)
    } else {
        format!("~{rows} rows")
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "approximate display string for estimated table row count"
)]
const fn rows_to_f64(rows: u64) -> f64 {
    rows as f64
}

// ---------------------------------------------------------------------------
// Vector Icons (14x14 / 12x12 / 32x32 GPUI canvas)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct DbIconPalette {
    pg: Hsla,
    mysql: Hsla,
    mariadb: Hsla,
    sqlite: Hsla,
    mongodb: Hsla,
    redis: Hsla,
    schema: Hsla,
    table: Hsla,
    view: Hsla,
    index: Hsla,
    sequence: Hsla,
    function: Hsla,
    column: Hsla,
    folder: Hsla,
}

impl DbIconPalette {
    fn from_theme(theme: &KovaTheme) -> Self {
        if theme.active.metadata.polarity == ThemePolarity::Dark {
            Self {
                pg: rgb_hex(0x0060_A5FA),
                mysql: rgb_hex(0x0056_D4DD),
                mariadb: rgb_hex(0x00F6_C177),
                sqlite: rgb_hex(0x0098_E08D),
                mongodb: rgb_hex(0x004A_DE80),
                redis: rgb_hex(0x00F8_7171),
                schema: rgb_hex(0x007D_D3FC),
                table: rgb_hex(0x0060_A5FA),
                view: rgb_hex(0x007D_D3FC),
                index: rgb_hex(0x00F6_C177),
                sequence: rgb_hex(0x00C7_92EA),
                function: rgb_hex(0x0082_AAFF),
                column: hsla_from_rgba(theme.text().secondary),
                folder: rgb_hex(0x009A_A4B6),
            }
        } else {
            Self {
                pg: rgb_hex(0x001D_4ED8),
                mysql: rgb_hex(0x000E_7490),
                mariadb: rgb_hex(0x00B4_5309),
                sqlite: rgb_hex(0x0015_803D),
                mongodb: rgb_hex(0x0016_6534),
                redis: rgb_hex(0x00B9_1C1C),
                schema: rgb_hex(0x0002_84C7),
                table: rgb_hex(0x0025_63EB),
                view: rgb_hex(0x000E_7490),
                index: rgb_hex(0x00B4_5309),
                sequence: rgb_hex(0x007C_3AED),
                function: rgb_hex(0x001E_40AF),
                column: hsla_from_rgba(theme.text().secondary),
                folder: hsla_from_rgba(theme.text().secondary),
            }
        }
    }

    const fn engine_color(self, engine: DbEngine) -> Hsla {
        match engine {
            DbEngine::PostgreSql => self.pg,
            DbEngine::MySql => self.mysql,
            DbEngine::MariaDb => self.mariadb,
            DbEngine::Sqlite => self.sqlite,
            DbEngine::MongoDb => self.mongodb,
            DbEngine::Redis => self.redis,
        }
    }
}

fn rgb_hex(rgb: u32) -> Hsla {
    let [_, r, g, b] = rgb.to_be_bytes();
    gpui::Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: 1.0,
    }
    .into()
}

pub(crate) fn render_engine_icon(engine: DbEngine, theme: &KovaTheme) -> AnyElement {
    let color = DbIconPalette::from_theme(theme).engine_color(engine);
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        paint_small_cylinder(ox, oy, window, color);
    })
}

fn paint_small_cylinder(ox: f32, oy: f32, window: &mut Window, color: Hsla) {
    let mut builder = PathBuilder::stroke(px(1.25));
    builder.move_to(pt(ox, oy, 2.4, 3.8));
    builder.cubic_bezier_to(
        pt(ox, oy, 11.6, 3.8),
        pt(ox, oy, 4.0, 1.9),
        pt(ox, oy, 10.0, 1.9),
    );
    builder.cubic_bezier_to(
        pt(ox, oy, 2.4, 3.8),
        pt(ox, oy, 10.0, 5.7),
        pt(ox, oy, 4.0, 5.7),
    );
    builder.move_to(pt(ox, oy, 2.4, 3.8));
    builder.line_to(pt(ox, oy, 2.4, 10.3));
    builder.move_to(pt(ox, oy, 11.6, 3.8));
    builder.line_to(pt(ox, oy, 11.6, 10.3));
    builder.move_to(pt(ox, oy, 2.4, 7.1));
    builder.cubic_bezier_to(
        pt(ox, oy, 11.6, 7.1),
        pt(ox, oy, 4.0, 8.8),
        pt(ox, oy, 10.0, 8.8),
    );
    builder.move_to(pt(ox, oy, 2.4, 10.3));
    builder.cubic_bezier_to(
        pt(ox, oy, 11.6, 10.3),
        pt(ox, oy, 4.0, 12.1),
        pt(ox, oy, 10.0, 12.1),
    );
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn render_schema_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        paint_outlined_rounded_rect(window, (ox, oy), (2.2, 2.2, 9.6, 9.6), 2.0, 1.25, color);
        stroke_segments(
            window,
            1.2,
            color,
            &[&[(2.4, 5.4), (11.6, 5.4)], &[(5.8, 5.4), (5.8, 11.6)]],
            ox,
            oy,
        );
    })
}

fn render_table_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        paint_outlined_rounded_rect(window, (ox, oy), (2.0, 2.4, 10.0, 9.2), 1.6, 1.25, color);
        stroke_segments(
            window,
            1.1,
            color,
            &[
                &[(2.2, 5.2), (11.8, 5.2)],
                &[(2.2, 8.4), (11.8, 8.4)],
                &[(5.6, 5.2), (5.6, 11.4)],
                &[(8.8, 5.2), (8.8, 11.4)],
            ],
            ox,
            oy,
        );
    })
}

fn render_view_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        let mut builder = PathBuilder::stroke(px(1.25));
        builder.move_to(pt(ox, oy, 1.8, 7.0));
        builder.cubic_bezier_to(
            pt(ox, oy, 12.2, 7.0),
            pt(ox, oy, 4.2, 3.2),
            pt(ox, oy, 9.8, 3.2),
        );
        builder.cubic_bezier_to(
            pt(ox, oy, 1.8, 7.0),
            pt(ox, oy, 9.8, 10.8),
            pt(ox, oy, 4.2, 10.8),
        );
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
        paint_outlined_rounded_rect(window, (ox, oy), (5.3, 5.3, 3.4, 3.4), 1.7, 1.2, color);
    })
}

fn render_index_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        stroke_segments(
            window,
            1.3,
            color,
            &[&[
                (8.0, 1.8),
                (4.2, 7.3),
                (7.6, 7.3),
                (6.0, 12.2),
                (9.8, 6.7),
                (6.4, 6.7),
                (8.0, 1.8),
            ]],
            ox,
            oy,
        );
    })
}

fn render_sequence_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        stroke_segments(
            window,
            1.25,
            color,
            &[
                &[(3.0, 4.0), (4.4, 2.8), (4.4, 11.0)],
                &[(7.4, 5.2), (11.2, 5.2)],
                &[(7.4, 8.8), (11.2, 8.8)],
                &[(9.3, 3.3), (9.3, 10.7)],
            ],
            ox,
            oy,
        );
    })
}

fn render_function_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        let mut builder = PathBuilder::stroke(px(1.3));
        builder.move_to(pt(ox, oy, 9.8, 2.8));
        builder.cubic_bezier_to(
            pt(ox, oy, 4.4, 11.4),
            pt(ox, oy, 7.0, 2.0),
            pt(ox, oy, 7.2, 12.0),
        );
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
        stroke_segments(window, 1.25, color, &[&[(4.4, 6.8), (9.6, 6.8)]], ox, oy);
    })
}

fn render_column_icon(color: Hsla) -> AnyElement {
    vector_icon(12.0, 12.0, move |ox, oy, window| {
        paint_outlined_rounded_rect(window, (ox, oy), (2.2, 1.8, 7.6, 8.4), 1.4, 1.15, color);
        stroke_segments(
            window,
            1.1,
            color,
            &[&[(2.4, 4.6), (9.6, 4.6)], &[(2.4, 7.4), (9.6, 7.4)]],
            ox,
            oy,
        );
    })
}

fn render_plus_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        stroke_segments(
            window,
            1.4,
            color,
            &[&[(7.0, 2.8), (7.0, 11.2)], &[(2.8, 7.0), (11.2, 7.0)]],
            ox,
            oy,
        );
    })
}

/// Crisp spark/send-to-agent icon for the narrow Database Explorer header.
fn render_send_ddl_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        stroke_segments(
            window,
            1.3,
            color,
            &[&[
                (7.0, 1.8),
                (8.4, 5.6),
                (12.2, 7.0),
                (8.4, 8.4),
                (7.0, 12.2),
                (5.6, 8.4),
                (1.8, 7.0),
                (5.6, 5.6),
                (7.0, 1.8),
            ]],
            ox,
            oy,
        );
    })
}

/// Compacts verbose database server version banners (e.g. `"PostgreSQL 16.16 on aarch64-unknown…"`)
/// into a short version token (`"16.16"`) so connection names stay readable in narrow trees.
fn compact_server_version(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(tok) = trimmed
        .split_whitespace()
        .find(|part| part.chars().next().is_some_and(|c| c.is_ascii_digit()))
    {
        return tok.trim_end_matches([',', ';']).to_owned();
    }
    trimmed.chars().take(12).collect()
}

/// Compacts verbose SQL type names so column names always remain readable in narrow trees.
fn compact_sql_type(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "timestamp with time zone" => "timestamptz".to_owned(),
        "timestamp without time zone" => "timestamp".to_owned(),
        "time with time zone" => "timetz".to_owned(),
        "time without time zone" => "time".to_owned(),
        "character varying" => "varchar".to_owned(),
        "double precision" => "float8".to_owned(),
        "integer" => "int4".to_owned(),
        "bigint" => "int8".to_owned(),
        "smallint" => "int2".to_owned(),
        "boolean" => "bool".to_owned(),
        _ if lower.starts_with("character varying(") => {
            format!("varchar{}", &trimmed["character varying".len()..])
        }
        _ => trimmed.to_owned(),
    }
}

fn render_refresh_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        let mut builder = PathBuilder::stroke(px(1.35));
        builder.move_to(pt(ox, oy, 10.6, 4.6));
        builder.cubic_bezier_to(
            pt(ox, oy, 3.2, 7.0),
            pt(ox, oy, 8.0, 2.0),
            pt(ox, oy, 3.4, 3.4),
        );
        builder.cubic_bezier_to(
            pt(ox, oy, 10.8, 9.6),
            pt(ox, oy, 3.4, 11.2),
            pt(ox, oy, 8.6, 11.6),
        );
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
        stroke_segments(
            window,
            1.3,
            color,
            &[&[(8.2, 4.8), (11.0, 4.8), (11.0, 2.2)]],
            ox,
            oy,
        );
    })
}

fn render_console_icon(color: Hsla) -> AnyElement {
    vector_icon(14.0, 14.0, move |ox, oy, window| {
        paint_outlined_rounded_rect(window, (ox, oy), (1.8, 2.5, 10.4, 9.0), 1.6, 1.2, color);
        stroke_segments(
            window,
            1.25,
            color,
            &[
                &[(3.8, 5.2), (6.0, 7.0), (3.8, 8.8)],
                &[(6.8, 8.8), (10.0, 8.8)],
            ],
            ox,
            oy,
        );
    })
}

fn render_search_icon(color: Hsla) -> AnyElement {
    vector_icon(12.0, 12.0, move |ox, oy, window| {
        paint_outlined_rounded_rect(window, (ox, oy), (1.8, 1.8, 6.2, 6.2), 3.1, 1.15, color);
        stroke_segments(window, 1.2, color, &[&[(7.2, 7.2), (10.2, 10.2)]], ox, oy);
    })
}

fn render_empty_cylinder_32(color: Hsla) -> AnyElement {
    vector_icon(32.0, 32.0, move |ox, oy, window| {
        let mut builder = PathBuilder::stroke(px(1.6));
        builder.move_to(pt(ox, oy, 5.6, 8.8));
        builder.cubic_bezier_to(
            pt(ox, oy, 26.4, 8.8),
            pt(ox, oy, 9.2, 4.4),
            pt(ox, oy, 22.8, 4.4),
        );
        builder.cubic_bezier_to(
            pt(ox, oy, 5.6, 8.8),
            pt(ox, oy, 22.8, 13.2),
            pt(ox, oy, 9.2, 13.2),
        );
        builder.move_to(pt(ox, oy, 5.6, 8.8));
        builder.line_to(pt(ox, oy, 5.6, 23.6));
        builder.move_to(pt(ox, oy, 26.4, 8.8));
        builder.line_to(pt(ox, oy, 26.4, 23.6));
        builder.move_to(pt(ox, oy, 5.6, 16.2));
        builder.cubic_bezier_to(
            pt(ox, oy, 26.4, 16.2),
            pt(ox, oy, 9.2, 20.2),
            pt(ox, oy, 22.8, 20.2),
        );
        builder.move_to(pt(ox, oy, 5.6, 23.6));
        builder.cubic_bezier_to(
            pt(ox, oy, 26.4, 23.6),
            pt(ox, oy, 9.2, 27.6),
            pt(ox, oy, 22.8, 27.6),
        );
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
    })
}

pub(crate) fn render_header_database_icon(color: Hsla) -> AnyElement {
    vector_icon(16.0, 16.0, move |ox, oy, window| {
        paint_database_cylinder_icon(ox, oy, window, color);
    })
}

// ---------------------------------------------------------------------------
// WorkspaceShell GPUI integration
// ---------------------------------------------------------------------------

impl WorkspaceShell {
    /// Handles keyboard input when the left `Database` mode owns focus.
    pub(crate) fn handle_database_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let outcome = self.db_explorer.handle_key(keystroke);
        match outcome {
            DbTreeKeyOutcome::Consumed => {
                if let Some(idx) = self.db_explorer.selected_index() {
                    self.db_scroll.scroll_to_item(idx, ScrollStrategy::Center);
                }
                true
            }
            DbTreeKeyOutcome::Command(cmd) => {
                self.dispatch_database_command(*cmd, window, cx);
                true
            }
            DbTreeKeyOutcome::CopyText { text, notice } => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.set_notice(crate::document::StatusKind::Info, notice, cx);
                true
            }
            DbTreeKeyOutcome::Ignored => false,
        }
    }

    pub(super) fn hide_database_dock(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.db_explorer.set_filter_active(false);
        if self.dock_layout.left_open == Some(DockToolId::Database) {
            self.dock_layout
                .toggle_tool(DockToolId::Database, self.active_pane());
        }
        self.focus_active_editor(window, cx);
    }

    fn click_database_row(
        &mut self,
        row: usize,
        click_count: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.db_explorer.set_filter_active(false);
        self.db_explorer.select_index(row);
        self.focus_dock(FocusedRegion::ProjectDock, window, cx);
        let Some(entry) = self.db_explorer.visible_rows().get(row).cloned() else {
            return;
        };
        let cmd = if click_count >= 2 {
            self.db_explorer.activate_key(&entry.key)
        } else if entry.expandable {
            self.db_explorer.toggle_expand(&entry.key)
        } else if matches!(
            entry.kind,
            DbTreeRowKind::Placeholder(PlaceholderKind::Error(_))
        ) {
            self.db_explorer.activate_key(&entry.key)
        } else {
            None
        };
        if let Some(cmd) = cmd {
            self.dispatch_database_command(cmd, window, cx);
        }
        cx.notify();
    }

    /// Renders the `Database` left dock island (`header` + `filter bar` + virtualized tree / empty state + discovered section).
    pub(crate) fn render_database_dock(
        &self,
        island: Stateful<Div>,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<KovaTheme>();
        let cp = ControlPalette::from_theme(theme);
        let (connected, total) = self.db_explorer.connection_counts();
        let any_loading = self.db_explorer.visible_sources().iter().any(|s| {
            matches!(s.summary.status, ConnectionStatus::Connecting)
                || matches!(s.schemas, LoadState::Loading)
        });
        let can_send_ddl = self.db_explorer.can_send_ddl_for_selected();

        let header =
            Self::render_database_header(connected, total, any_loading, can_send_ddl, p, cx);
        let filter_bar = self.render_database_filter_bar(p, cx);

        let body: AnyElement = if total == 0 {
            Self::render_database_empty_state(p, &cp, cx).into_any_element()
        } else {
            uniform_list(
                "database-explorer-tree",
                self.db_explorer.visible_rows().len(),
                cx.processor(Self::render_database_tree_rows),
            )
            .track_scroll(self.db_scroll.clone())
            .flex_1()
            .w_full()
            .py(px(4.0))
            .into_any_element()
        };

        let mut dock = island.child(header).child(filter_bar).child(body);
        if !self.db_explorer.discovered_sources().is_empty() {
            dock = dock.child(self.render_discovered_sources_section(p, &cp, cx));
        }
        dock
    }

    fn render_discovered_sources_section(
        &self,
        p: Palette,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let mut section = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .px(px(10.0))
            .py(px(8.0))
            .border_t_1()
            .border_color(p.border_subtle)
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_muted)
                    .child("Discovered (non-secret)"),
            );

        for (idx, item) in self.db_explorer.discovered_sources().iter().enumerate() {
            let label = item.config.effective_name();
            let detail = format!(
                "{} · {}",
                item.source_file.display(),
                item.config.preview_url()
            );
            section = section.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w(px(0.0))
                            .flex_1()
                            .overflow_hidden()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.text_primary)
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .child(label),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.text_muted)
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .child(detail),
                            ),
                    )
                    .child(
                        Button::new("Save", PluginVariant::Muted)
                            .render(SharedString::from(format!("db-discovered-save-{idx}")), cp)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                if let Some(cmd) =
                                    this.db_explorer.save_discovered_source_command(idx)
                                {
                                    this.dispatch_database_command(cmd, window, cx);
                                }
                            })),
                    ),
            );
        }
        section
    }

    fn render_database_header(
        connected: usize,
        total: usize,
        any_loading: bool,
        can_send_ddl: bool,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let mut left = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .min_w(px(0.0))
            .overflow_hidden()
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_primary)
                    .child("Database"),
            );
        if total > 0 {
            left = left.child(
                div()
                    .text_size(px(10.5))
                    .text_color(p.text_muted)
                    .child(format!("{connected}/{total}")),
            );
        }

        div()
            .h(px(DOCK_HEADER_HEIGHT_PX))
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .border_b_1()
            .border_color(p.border_subtle)
            .child(left)
            .child(Self::render_database_header_actions(
                any_loading,
                can_send_ddl,
                p,
                cx,
            ))
    }

    fn render_database_header_actions(
        any_loading: bool,
        can_send_ddl: bool,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let action_btn = |id: &'static str| {
            div()
                .id(id)
                .w(px(22.0))
                .h(px(22.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .cursor_pointer()
                .hover(move |s| s.bg(p.hover))
        };
        let refresh_color = if any_loading {
            p.border_focus
        } else {
            p.text_secondary
        };
        let mut actions = div().flex().items_center().gap(px(2.0)).child(
            action_btn("db-btn-add")
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.open_add_data_source_modal(None, window, cx);
                }))
                .child(render_plus_icon(p.text_secondary)),
        );
        if can_send_ddl {
            let ddl_color = p.border_focus;
            actions = actions.child(
                action_btn("db-btn-send-ddl-agent")
                    .tooltip(move |_window, cx| {
                        let theme = cx.global::<KovaTheme>();
                        let bg = hsla_from_rgba(theme.surfaces().elevated);
                        let border = hsla_from_rgba(theme.borders().strong);
                        let fg = hsla_from_rgba(theme.text().primary);
                        cx.new(|_| FkTooltipView {
                            bg,
                            border,
                            fg,
                            text: "Send DDL to Agent".to_owned(),
                        })
                        .into()
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.trigger_send_selected_ddl_to_agent(window, cx);
                    }))
                    .child(render_send_ddl_icon(ddl_color)),
            );
        }
        actions
            .child(
                action_btn("db-btn-refresh")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        let cmds = this.db_explorer.refresh_selected_or_all();
                        for cmd in cmds {
                            this.dispatch_database_command(cmd, window, cx);
                        }
                        cx.notify();
                    }))
                    .child(render_refresh_icon(refresh_color)),
            )
            .child(
                action_btn("db-btn-console")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        if let Some(cmd) = this.db_explorer.open_console_command() {
                            this.dispatch_database_command(cmd, window, cx);
                        } else {
                            this.set_notice(
                                crate::document::StatusKind::Info,
                                "Add a data source before opening a Query Console".to_owned(),
                                cx,
                            );
                        }
                    }))
                    .child(render_console_icon(p.text_secondary)),
            )
            .child(
                action_btn("db-btn-collapse-all")
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.db_explorer.collapse_all();
                        cx.notify();
                    }))
                    .child(render_collapse_all_icon(p.text_secondary)),
            )
            .child(
                action_btn("db-btn-hide")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.hide_database_dock(window, cx);
                    }))
                    .child(render_hide_icon(p.text_secondary)),
            )
    }

    fn render_database_filter_bar(&self, p: Palette, cx: &Context<'_, Self>) -> Stateful<Div> {
        let query = self.db_explorer.filter_query();
        let active = self.db_explorer.is_filter_active();
        let (before, after) = self.db_explorer.filter().split_at_cursor();
        let border = if active {
            p.border_focus
        } else {
            p.border_subtle
        };

        let mut text_box = div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(11.0));

        if query.is_empty() && !active {
            text_box = text_box
                .text_color(p.text_muted)
                .child("Filter tables, columns, views…");
        } else {
            text_box = text_box
                .text_color(p.text_primary)
                .child(before.to_owned())
                .when(active, |el| {
                    el.child(div().w(px(1.5)).h(px(13.0)).bg(p.tab_indicator))
                })
                .child(after.to_owned());
        }

        div()
            .id("db-filter-bar")
            .h(px(DB_FILTER_BAR_HEIGHT_PX))
            .flex_none()
            .mx(px(6.0))
            .mt(px(6.0))
            .mb(px(2.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .rounded(px(6.0))
            .bg(p.input)
            .border_1()
            .border_color(border)
            .cursor_text()
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.db_explorer.set_filter_active(true);
                this.focus_dock(FocusedRegion::ProjectDock, window, cx);
                cx.notify();
            }))
            .child(render_search_icon(p.text_muted))
            .child(text_box)
    }

    fn render_database_empty_state(p: Palette, cp: &ControlPalette, cx: &Context<'_, Self>) -> Div {
        div()
            .flex_1()
            .w_full()
            .px(px(16.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .child(render_empty_cylinder_32(p.text_muted))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(p.text_secondary)
                    .child("No data sources configured"),
            )
            .child(
                Button::new("+ Add Data Source", PluginVariant::Primary)
                    .render("db-empty-add-source", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.open_add_data_source_modal(None, window, cx);
                    })),
            )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "virtualized row layout for all relational node kinds in a single uniform_list pass"
    )]
    fn render_database_tree_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<Stateful<Div>> {
        let theme = cx.global::<KovaTheme>();
        let p = Palette::from_theme(theme);
        let cp = ControlPalette::from_theme(theme);
        let icons = DbIconPalette::from_theme(theme);
        let selected = self.db_explorer.selected_index();
        let dock_focused = self.dock_layout.focused == FocusedRegion::ProjectDock;
        let show_indent_guides = self.show_indent_guides;

        let mut inactive_sel = p.active;
        inactive_sel.a *= 0.65;

        let rows = self.db_explorer.visible_range(range.clone()).to_vec();
        rows.into_iter()
            .enumerate()
            .map(|(offset, node)| {
                let row_idx = range.start + offset;
                let indent = 6.0 + f32::from(node.depth) * DB_TREE_INDENT_PX;
                let mut inner = div()
                    .relative()
                    .flex_1()
                    .h_full()
                    .pl(px(indent))
                    .pr(px(8.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(12.0))
                    .overflow_hidden();

                inner = if Some(row_idx) == selected {
                    inner.bg(if dock_focused { p.active } else { inactive_sel })
                } else {
                    inner.hover(move |s| s.bg(p.hover))
                };

                if show_indent_guides {
                    for level in 0..node.depth {
                        inner = inner.child(
                            div()
                                .absolute()
                                .top(px(0.0))
                                .bottom(px(0.0))
                                .left(px(6.0 + f32::from(level) * DB_TREE_INDENT_PX + 7.0))
                                .w(px(1.0))
                                .bg(p.border_subtle),
                        );
                    }
                }

                let chevron_slot = if node.expandable {
                    div()
                        .w(px(12.0))
                        .h(px(16.0))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(render_chevron(node.expanded, p.text_secondary))
                } else {
                    div().w(px(12.0)).h(px(16.0)).flex_none()
                };

                inner = inner.child(chevron_slot);
                inner = render_db_row_content(inner, &node, &icons, p, &cp);

                div()
                    .id(("db-tree-row", row_idx))
                    .h(px(DB_ROW_HEIGHT_PX))
                    .w_full()
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        this.click_database_row(row_idx, event.click_count(), window, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.open_database_context_menu(row_idx, event.position, window, cx);
                        }),
                    )
                    .child(inner)
            })
            .collect()
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "single flat match rendering each DbTreeRowKind cleanly with inline badges"
)]
fn render_db_row_content(
    mut inner: Div,
    node: &DbTreeRow,
    icons: &DbIconPalette,
    p: Palette,
    cp: &ControlPalette,
) -> Div {
    match &node.kind {
        DbTreeRowKind::DataSource {
            engine,
            status,
            environment,
            read_only,
            server_version,
        } => {
            let dot_color = match status {
                ConnectionStatus::Connected { .. } => p.run_icon,
                ConnectionStatus::Connecting => p.warning,
                ConnectionStatus::Error(_) => p.error,
                ConnectionStatus::Disconnected => p.text_muted,
            };
            let engine_color = icons.engine_color(*engine);
            inner = inner
                .child(vector_icon(14.0, 14.0, move |ox, oy, window| {
                    paint_small_cylinder(ox, oy, window, engine_color);
                }))
                .child(
                    div()
                        .size(px(6.0))
                        .flex_none()
                        .rounded(px(3.0))
                        .bg(dot_color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_primary)
                        .child(node.label.clone()),
                );
            if *read_only || *environment == EnvironmentTag::Prod {
                inner = inner.child(render_compact_pill(
                    "READ-ONLY",
                    cp.muted.subtle_bg,
                    cp.muted.border,
                    cp.muted.subtle_fg,
                ));
            }
            if let Some(badge_text) = environment.explorer_badge_label() {
                let colors = match environment {
                    EnvironmentTag::Prod => cp.danger,
                    EnvironmentTag::Staging => cp.warning,
                    EnvironmentTag::Dev => cp.accent,
                    EnvironmentTag::None => cp.muted,
                };
                inner = inner.child(render_compact_pill(
                    badge_text,
                    colors.subtle_bg,
                    colors.border,
                    colors.subtle_fg,
                ));
            } else if let Some(ver) = server_version {
                let short_ver = compact_server_version(ver);
                if !short_ver.is_empty() {
                    inner = inner.child(
                        div()
                            .flex_none()
                            .text_size(px(10.0))
                            .text_color(p.text_muted)
                            .child(short_ver),
                    );
                }
            }
            inner
        }
        DbTreeRowKind::Schema { loading } => {
            inner = inner.child(render_schema_icon(icons.schema)).child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(p.text_primary)
                    .child(node.label.clone()),
            );
            if *loading {
                inner = inner.child(
                    div()
                        .flex_none()
                        .text_size(px(10.5))
                        .text_color(p.border_focus)
                        .child("…"),
                );
            }
            inner
        }
        DbTreeRowKind::Category { count, .. } => {
            let folder_color = icons.folder;
            inner = inner
                .child(vector_icon(14.0, 14.0, move |ox, oy, window| {
                    paint_folder_outline(ox, oy, window, 1.25, folder_color);
                }))
                .child(
                    div()
                        .text_color(p.text_secondary)
                        .font_weight(FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child(node.label.clone()),
                );
            if let Some(count) = count {
                inner = inner.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(p.text_muted)
                        .child(format!("({count})")),
                );
            }
            inner
        }
        DbTreeRowKind::Table { estimated_rows } => {
            inner = inner.child(render_table_icon(icons.table)).child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(p.text_primary)
                    .child(node.label.clone()),
            );
            if let Some(rows) = estimated_rows {
                inner = inner.child(
                    div()
                        .flex_none()
                        .text_size(px(10.5))
                        .text_color(p.text_muted)
                        .child(format_row_count(*rows)),
                );
            }
            inner
        }
        DbTreeRowKind::View => inner.child(render_view_icon(icons.view)).child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_color(p.text_primary)
                .child(node.label.clone()),
        ),
        DbTreeRowKind::Column {
            data_type,
            nullable,
            is_primary_key,
            foreign_key,
            default_expr: _,
        } => {
            inner = inner.child(render_column_icon(icons.column)).child(
                div()
                    .flex_1()
                    .min_w(px(56.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(SharedString::from("JetBrains Mono"))
                    .text_color(p.text_primary)
                    .child(node.label.clone()),
            );
            if *is_primary_key {
                inner = inner.child(render_compact_pill(
                    "PK",
                    cp.warning.subtle_bg,
                    cp.warning.border,
                    cp.warning.subtle_fg,
                ));
            }
            if let Some(fk) = foreign_key {
                let tip = fk.tooltip_label();
                let pill = render_compact_pill(
                    "FK",
                    cp.accent.subtle_bg,
                    cp.accent.border,
                    cp.accent.subtle_fg,
                )
                .id(("db-fk-badge", tip.len()))
                .tooltip(move |_window, cx| {
                    let theme = cx.global::<KovaTheme>();
                    let bg = hsla_from_rgba(theme.surfaces().elevated);
                    let border = hsla_from_rgba(theme.borders().strong);
                    let fg = hsla_from_rgba(theme.text().primary);
                    let tip = tip.clone();
                    cx.new(|_| FkTooltipView {
                        bg,
                        border,
                        fg,
                        text: tip,
                    })
                    .into()
                });
                inner = inner.child(pill);
            }
            let short_type = compact_sql_type(data_type);
            let type_label = if *nullable {
                format!("{short_type}?")
            } else {
                short_type
            };
            inner.child(
                div()
                    .flex_shrink()
                    .max_w(px(108.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(SharedString::from("JetBrains Mono"))
                    .text_size(px(10.5))
                    .text_color(p.text_muted)
                    .child(type_label),
            )
        }
        DbTreeRowKind::Index {
            is_unique,
            method,
            columns_summary,
        } => {
            inner = inner.child(render_index_icon(icons.index)).child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(p.text_primary)
                    .child(node.label.clone()),
            );
            if *is_unique {
                inner = inner.child(render_compact_pill(
                    "UQ",
                    cp.accent.subtle_bg,
                    cp.accent.border,
                    cp.accent.subtle_fg,
                ));
            } else if let Some(method) = method {
                inner = inner.child(render_compact_pill(
                    method.to_ascii_uppercase(),
                    cp.muted.subtle_bg,
                    cp.muted.border,
                    cp.muted.subtle_fg,
                ));
            }
            inner.child(
                div()
                    .flex_none()
                    .text_size(px(10.5))
                    .text_color(p.text_muted)
                    .child(columns_summary.clone()),
            )
        }
        DbTreeRowKind::Sequence { detail } => inner
            .child(render_sequence_icon(icons.sequence))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(p.text_primary)
                    .child(node.label.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .font_family(SharedString::from("JetBrains Mono"))
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(detail.clone()),
            ),
        DbTreeRowKind::Function { signature } => inner
            .child(render_function_icon(icons.function))
            .child(
                div()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(p.text_primary)
                    .child(node.label.clone()),
            )
            .child(
                div()
                    .ml_auto()
                    .flex_none()
                    .font_family(SharedString::from("JetBrains Mono"))
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(signature.clone()),
            ),
        DbTreeRowKind::Placeholder(kind) => {
            let color = match kind {
                PlaceholderKind::Error(_) => p.error,
                PlaceholderKind::Loading | PlaceholderKind::Empty => p.text_muted,
            };
            inner.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(11.5))
                    .text_color(color)
                    .child(node.label.clone()),
            )
        }
    }
}

fn render_compact_pill(label: impl Into<SharedString>, bg: Hsla, border: Hsla, fg: Hsla) -> Div {
    div()
        .h(px(15.0))
        .px(px(4.0))
        .flex_none()
        .flex()
        .items_center()
        .rounded(px(3.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(9.5))
        .font_weight(FontWeight::BOLD)
        .text_color(fg)
        .child(label.into())
}

struct FkTooltipView {
    bg: Hsla,
    border: Hsla,
    fg: Hsla,
    text: String,
}

impl gpui::Render for FkTooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<'_, Self>) -> impl IntoElement {
        div()
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(5.0))
            .bg(self.bg)
            .border_1()
            .border_color(self.border)
            .shadow_md()
            .text_size(px(11.0))
            .text_color(self.fg)
            .child(self.text.clone())
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "unit tests assert deterministic database explorer tree state, filtering, and keyboard actions"
    )]

    use std::path::PathBuf;

    use crate::database::{
        ConnectionScope, PasswordStorage, SecretRef, SshTunnelConfig, SslConfig,
    };

    use super::*;

    fn sample_source(id: &str, name: &str) -> DataSourceSummary {
        DataSourceSummary {
            config: DataSourceConfig {
                id: DataSourceId(id.to_owned()),
                name: name.to_owned(),
                engine: DbEngine::PostgreSql,
                scope: ConnectionScope::Global,
                host: Some("localhost".to_owned()),
                port: Some(5432),
                database: Some("app".to_owned()),
                file_path: None,
                username: Some("postgres".to_owned()),
                environment: EnvironmentTag::Prod,
                read_only: true,
                ssl: SslConfig::default(),
                ssh: SshTunnelConfig::default(),
                password_storage: PasswordStorage::Keychain,
                secret_ref: SecretRef::Keychain(DataSourceId(id.to_owned())),
            },
            status: ConnectionStatus::Connected {
                server_version: Some("PostgreSQL 16.4".to_owned()),
            },
        }
    }

    fn populated_model() -> DatabaseExplorerModel {
        let mut model = DatabaseExplorerModel::new();
        let id = DataSourceId("pg-prod".to_owned());
        model.set_sources(vec![sample_source("pg-prod", "prod-orders-pg")]);
        model.apply_event(DatabaseEvent::SchemasLoaded {
            source_id: id.clone(),
            schemas: vec![SchemaMeta {
                name: "public".to_owned(),
                objects_state: LoadState::NotLoaded,
            }],
        });
        model.apply_event(DatabaseEvent::SchemaObjectsLoaded {
            source_id: id.clone(),
            schema: "public".to_owned(),
            objects: SchemaObjects {
                tables: vec![
                    TableMeta {
                        schema: "public".to_owned(),
                        name: "orders".to_owned(),
                        estimated_rows: Some(48_200),
                        columns_state: LoadState::NotLoaded,
                    },
                    TableMeta {
                        schema: "public".to_owned(),
                        name: "customers".to_owned(),
                        estimated_rows: Some(1_200),
                        columns_state: LoadState::NotLoaded,
                    },
                ],
                views: vec![ViewMeta {
                    schema: "public".to_owned(),
                    name: "v_daily_revenue".to_owned(),
                    columns_state: LoadState::NotLoaded,
                }],
                indexes: vec![IndexMeta {
                    schema: "public".to_owned(),
                    name: "idx_orders_customer".to_owned(),
                    table_name: "orders".to_owned(),
                    is_unique: true,
                    is_primary: false,
                    method: Some("btree".to_owned()),
                    columns: vec!["customer_id".to_owned()],
                }],
                sequences: vec![SequenceMeta {
                    schema: "public".to_owned(),
                    name: "invoice_number_seq".to_owned(),
                    data_type: "bigint".to_owned(),
                    increment_by: 1,
                }],
                functions: vec![FunctionMeta {
                    schema: "public".to_owned(),
                    name: "calc_order_tax".to_owned(),
                    args_signature: "uuid".to_owned(),
                    return_type: "numeric".to_owned(),
                    is_procedure: false,
                }],
            },
        });
        model.apply_event(DatabaseEvent::TableColumnsLoaded {
            source_id: id,
            schema: "public".to_owned(),
            table: "orders".to_owned(),
            columns: vec![
                ColumnMeta {
                    name: "id".to_owned(),
                    data_type: "uuid".to_owned(),
                    nullable: false,
                    is_primary_key: true,
                    foreign_key: None,
                    default_expr: None,
                    ordinal_position: 1,
                },
                ColumnMeta {
                    name: "customer_id".to_owned(),
                    data_type: "uuid".to_owned(),
                    nullable: false,
                    is_primary_key: false,
                    foreign_key: Some(ForeignKeyRef {
                        constraint_name: Some("fk_customer".to_owned()),
                        target_schema: "public".to_owned(),
                        target_table: "customers".to_owned(),
                        target_column: "id".to_owned(),
                        on_delete: Some("CASCADE".to_owned()),
                        on_update: None,
                    }),
                    default_expr: None,
                    ordinal_position: 2,
                },
            ],
        });
        model
    }

    #[test]
    fn lazy_expansion_emits_refresh_for_unloaded_nodes() {
        let mut model = DatabaseExplorerModel::new();
        let id = DataSourceId("local".to_owned());
        model.set_sources(vec![sample_source("local", "local-pg")]);

        // Expanding unloaded DataSource triggers Refresh(Source).
        let ds_key = DbNodeKey::DataSource(id.clone());
        assert_eq!(
            model.toggle_expand(&ds_key),
            Some(DatabaseCommand::Refresh {
                source_id: id.clone(),
                scope: RefreshScope::Source,
            })
        );
        assert_eq!(model.visible_rows().len(), 2);
        assert!(matches!(
            model.visible_rows()[1].kind,
            DbTreeRowKind::Placeholder(PlaceholderKind::Loading)
        ));

        model.apply_event(DatabaseEvent::SchemasLoaded {
            source_id: id.clone(),
            schemas: vec![SchemaMeta {
                name: "public".to_owned(),
                objects_state: LoadState::NotLoaded,
            }],
        });

        // Expanding unloaded Schema triggers Refresh(Schema).
        let schema_key = DbNodeKey::Schema(id.clone(), "public".to_owned());
        assert_eq!(
            model.toggle_expand(&schema_key),
            Some(DatabaseCommand::Refresh {
                source_id: id.clone(),
                scope: RefreshScope::Schema("public".to_owned()),
            })
        );

        // Expanding already-loaded Table emits Refresh(Table) if columns are NotLoaded.
        model.apply_event(DatabaseEvent::SchemaObjectsLoaded {
            source_id: id.clone(),
            schema: "public".to_owned(),
            objects: SchemaObjects {
                tables: vec![TableMeta {
                    schema: "public".to_owned(),
                    name: "orders".to_owned(),
                    estimated_rows: None,
                    columns_state: LoadState::NotLoaded,
                }],
                ..SchemaObjects::default()
            },
        });
        let cat_key = DbNodeKey::Category(id.clone(), "public".to_owned(), DbCategoryKind::Tables);
        assert_eq!(model.toggle_expand(&cat_key), None);
        let tbl_key = DbNodeKey::Table(id.clone(), "public".to_owned(), "orders".to_owned());
        assert_eq!(
            model.toggle_expand(&tbl_key),
            Some(DatabaseCommand::Refresh {
                source_id: id,
                scope: RefreshScope::Table {
                    schema: "public".to_owned(),
                    table: "orders".to_owned(),
                },
            })
        );
    }

    #[test]
    fn tree_renders_all_five_categories_and_filter_preserves_ancestors() {
        let mut model = populated_model();
        let id = DataSourceId("pg-prod".to_owned());

        model.expand_node(&DbNodeKey::DataSource(id.clone()));
        model.expand_node(&DbNodeKey::Schema(id.clone(), "public".to_owned()));
        let labels: Vec<&str> = model
            .visible_rows()
            .iter()
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec![
                "prod-orders-pg",
                "public",
                "Tables",
                "Views",
                "Indexes",
                "Sequences",
                "Functions",
            ]
        );

        // Collapse everything, then filter by column name `customer_id`.
        model.collapse_all();
        assert_eq!(model.visible_rows().len(), 1);
        model.set_filter("CUSTOMER_ID");
        let filtered_labels: Vec<&str> = model
            .visible_rows()
            .iter()
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(
            filtered_labels,
            vec![
                "prod-orders-pg",
                "public",
                "Tables",
                "orders",
                "customer_id",
            ]
        );

        // Clearing filter restores pre-filter collapsed state cleanly.
        model.clear_filter();
        assert_eq!(model.visible_rows().len(), 1);

        // Smoke-check sqlite summary formatting too.
        let sqlite = DataSourceSummary {
            config: DataSourceConfig {
                id: DataSourceId("sq".to_owned()),
                name: String::new(),
                engine: DbEngine::Sqlite,
                scope: ConnectionScope::Global,
                host: None,
                port: None,
                database: None,
                file_path: Some(PathBuf::from("/tmp/app.db")),
                username: None,
                environment: EnvironmentTag::None,
                read_only: false,
                ssl: SslConfig::default(),
                ssh: SshTunnelConfig::default(),
                password_storage: PasswordStorage::Prompt,
                secret_ref: SecretRef::Prompt,
            },
            status: ConnectionStatus::Disconnected,
        };
        assert_eq!(sqlite.config.effective_name(), "app.db");
    }

    #[test]
    fn keyboard_navigation_and_table_activation_emit_jump_to_data_limit_100() {
        let mut model = populated_model();
        let id = DataSourceId("pg-prod".to_owned());
        model.expand_node(&DbNodeKey::DataSource(id.clone()));
        model.expand_node(&DbNodeKey::Schema(id.clone(), "public".to_owned()));
        model.expand_node(&DbNodeKey::Category(
            id.clone(),
            "public".to_owned(),
            DbCategoryKind::Tables,
        ));

        let orders_key = DbNodeKey::Table(id.clone(), "public".to_owned(), "orders".to_owned());
        model.select_key(orders_key);
        assert_eq!(
            model.activate_selected(),
            Some(DatabaseCommand::JumpToData {
                source_id: id.clone(),
                schema: Some("public".to_owned()),
                table: "orders".to_owned(),
                limit: 100,
            })
        );

        // Ascend back to Tables category via Left arrow.
        model.collapse_or_ascend();
        assert_eq!(
            model.selected(),
            Some(&DbNodeKey::Category(
                id,
                "public".to_owned(),
                DbCategoryKind::Tables,
            ))
        );
    }

    #[test]
    fn virtualized_tree_handles_5000_plus_rows_smoothly() {
        let mut model = DatabaseExplorerModel::new();
        let id = DataSourceId("big".to_owned());
        model.set_sources(vec![sample_source("big", "big-db")]);
        model.apply_event(DatabaseEvent::SchemasLoaded {
            source_id: id.clone(),
            schemas: vec![SchemaMeta {
                name: "public".to_owned(),
                objects_state: LoadState::NotLoaded,
            }],
        });
        let tables: Vec<TableMeta> = (0..5_200_u64)
            .map(|i| TableMeta {
                schema: "public".to_owned(),
                name: format!("table_{i:04}"),
                estimated_rows: Some(i),
                columns_state: LoadState::NotLoaded,
            })
            .collect();
        model.apply_event(DatabaseEvent::SchemaObjectsLoaded {
            source_id: id.clone(),
            schema: "public".to_owned(),
            objects: SchemaObjects {
                tables,
                ..SchemaObjects::default()
            },
        });
        model.expand_node(&DbNodeKey::DataSource(id.clone()));
        model.expand_node(&DbNodeKey::Schema(id.clone(), "public".to_owned()));
        model.expand_node(&DbNodeKey::Category(
            id,
            "public".to_owned(),
            DbCategoryKind::Tables,
        ));

        assert!(model.visible_rows().len() > 5_200);
        assert_eq!(model.visible_range(100..120).len(), 20);
    }

    #[test]
    fn project_scoping_filters_foreign_profiles_and_preserves_selection_across_switches() {
        let mut model = DatabaseExplorerModel::new();
        let global = sample_source("global-pg", "Global PG");
        let mut proj_a = sample_source("alpha-pg", "Alpha Local");
        proj_a.config.scope = ConnectionScope::Project {
            project_id: "proj-alpha".to_owned(),
        };
        proj_a.config.environment = EnvironmentTag::Dev;
        proj_a.config.read_only = false;

        let mut proj_b = sample_source("beta-pg", "Beta Staging");
        proj_b.config.scope = ConnectionScope::Project {
            project_id: "proj-beta".to_owned(),
        };
        proj_b.config.environment = EnvironmentTag::Staging;
        proj_b.config.read_only = false;

        model.set_sources(vec![global, proj_a, proj_b]);

        // Activate project alpha: global + alpha visible, beta hidden.
        model.set_active_project(Some("proj-alpha"));
        let visible_a: Vec<&str> = model
            .visible_rows()
            .iter()
            .map(|r| r.key.source_id().as_str())
            .collect();
        assert_eq!(visible_a, vec!["global-pg", "alpha-pg"]);
        assert_eq!(model.connection_counts(), (2, 2));

        // Select alpha-pg explicitly.
        model.select_key(DbNodeKey::DataSource(DataSourceId("alpha-pg".to_owned())));
        assert_eq!(
            model.selected_source_for_project("proj-alpha"),
            Some(&DataSourceId("alpha-pg".to_owned()))
        );

        // Worktree switch within the SAME project must preserve selection without mutating credentials.
        let secret_before = model
            .source_config(&DataSourceId("alpha-pg".to_owned()))
            .expect("alpha")
            .secret_ref
            .clone();
        model.set_active_project(Some("proj-alpha"));
        assert_eq!(
            model.selected(),
            Some(&DbNodeKey::DataSource(DataSourceId("alpha-pg".to_owned())))
        );
        assert_eq!(
            model
                .source_config(&DataSourceId("alpha-pg".to_owned()))
                .expect("alpha")
                .secret_ref,
            secret_before
        );

        // Switch to project beta: global + beta visible, alpha hidden.
        model.set_active_project(Some("proj-beta"));
        let visible_b: Vec<&str> = model
            .visible_rows()
            .iter()
            .map(|r| r.key.source_id().as_str())
            .collect();
        assert_eq!(visible_b, vec!["global-pg", "beta-pg"]);
        model.select_key(DbNodeKey::DataSource(DataSourceId("beta-pg".to_owned())));

        // Switch back to project alpha: alpha-pg selection is restored.
        model.set_active_project(Some("proj-alpha"));
        assert_eq!(
            model.selected(),
            Some(&DbNodeKey::DataSource(DataSourceId("alpha-pg".to_owned())))
        );
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let unique = format!(
                "kova-107-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            );
            let dir = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    #[test]
    fn discovered_profile_carries_no_secrets_and_saves_cleanly() {
        let dir = TempDirGuard::new("discovered");
        let sentinel = "COMPOSE_SECRET_DO_NOT_LEAK_7711";
        std::fs::write(
            dir.path().join("docker-compose.yml"),
            format!(
                "services:\n  db:\n    image: postgres:16\n    ports:\n      - \"5434:5432\"\n    environment:\n      POSTGRES_DB: app_db\n      POSTGRES_USER: dev\n      POSTGRES_PASSWORD: {sentinel}\n"
            ),
        )
        .expect("write compose");

        let raw = kova_tools::db::discover_project_databases_for_project(dir.path(), "proj-alpha")
            .expect("discover");
        let discovered: Vec<DiscoveredDataSource> =
            raw.into_iter().map(DiscoveredDataSource::from).collect();
        assert_eq!(discovered.len(), 1);
        assert!(!format!("{discovered:?}").contains(sentinel));

        let mut model = DatabaseExplorerModel::new();
        model.set_active_project(Some("proj-alpha"));
        model.set_discovered_sources(discovered);

        let cmd = model
            .save_discovered_source_command(0)
            .expect("save discovered command");
        match cmd {
            DatabaseCommand::SaveDataSource {
                config,
                secrets,
                is_edit,
            } => {
                assert!(!is_edit);
                assert_eq!(secrets, DataSourceSecrets::default());
                assert_eq!(
                    config.scope,
                    ConnectionScope::Project {
                        project_id: "proj-alpha".to_owned()
                    }
                );
                assert!(!format!("{config:?}").contains(sentinel));
            }
            other => panic!("expected SaveDataSource, got {other:?}"),
        }
        assert_eq!(model.discovered_sources(), []);
        assert_eq!(model.visible_sources().len(), 1);
    }

    #[test]
    fn env_badges_prod_read_only_and_single_left_db_tree() {
        assert_eq!(EnvironmentTag::Dev.explorer_badge_label(), Some("LOCAL"));
        assert_eq!(
            EnvironmentTag::Staging.explorer_badge_label(),
            Some("STAGING")
        );
        assert_eq!(EnvironmentTag::Prod.explorer_badge_label(), Some("PROD"));
        assert_eq!(EnvironmentTag::None.explorer_badge_label(), None);

        // Even if a Prod config has read_only=false, effective_read_only and row kind force true.
        let mut prod = sample_source("prod-db", "Prod DB");
        prod.config.environment = EnvironmentTag::Prod;
        prod.config.read_only = false;
        assert!(prod.config.effective_read_only());
        match data_source_row_kind(&prod) {
            DbTreeRowKind::DataSource {
                environment,
                read_only,
                ..
            } => {
                assert_eq!(environment, EnvironmentTag::Prod);
                assert!(read_only);
            }
            other => panic!("expected DataSource row kind, got {other:?}"),
        }

        // Single DB tree invariant: Database lives strictly on Left dock.
        assert_eq!(DockToolId::Database.side(), crate::dock::DockSide::Left);
        let mut layout = crate::dock::DockLayoutState::default();
        layout.toggle_tool(DockToolId::Database, crate::dock::PaneId(1));
        assert_eq!(layout.left_open, Some(DockToolId::Database));
        assert_ne!(layout.right_open, Some(DockToolId::Database));
    }

    #[test]
    fn send_ddl_to_agent_routes_selected_object_and_worktree_with_redaction() {
        let mut model = populated_model();
        let id = DataSourceId("pg-prod".to_owned());
        let dir = TempDirGuard::new("ddl-route");
        let alpha_worktree_dir = dir.path().join("wt-alpha");
        let beta_worktree_dir = dir.path().join("wt-beta");
        std::fs::create_dir_all(&alpha_worktree_dir).expect("mkdir alpha");
        std::fs::create_dir_all(&beta_worktree_dir).expect("mkdir beta");
        let paths = kova_config::KovaPaths::from_roots(
            dir.path().join("cfg"),
            dir.path().join("data"),
            dir.path().join("cache"),
        )
        .expect("kova paths");
        let project_id = ProjectId::from_root(dir.path(), &paths).expect("project id");
        let wt_a = WorktreeId::from_root(&alpha_worktree_dir, &paths).expect("wt a");
        let wt_b = WorktreeId::from_root(&beta_worktree_dir, &paths).expect("wt b");

        // Schema selection routes Schema DDL to active worktree.
        model.select_key(DbNodeKey::Schema(id.clone(), "public".to_owned()));
        assert!(model.can_send_ddl_for_selected());
        let schema_cmd = model
            .send_ddl_to_agent_for_selected(project_id.clone(), wt_a.clone())
            .expect("schema send ddl");
        assert_eq!(
            schema_cmd,
            DatabaseCommand::SendDdlToAgent {
                source_id: id.clone(),
                object_kind: DbObjectKind::Schema,
                schema: Some("public".to_owned()),
                name: "public".to_owned(),
                project_id: project_id.clone(),
                worktree_id: wt_a.clone(),
            }
        );

        // Table selection routes Table DDL to captured worktree, while GenerateDdl still works.
        let table_key = DbNodeKey::Table(id.clone(), "public".to_owned(), "orders".to_owned());
        model.select_key(table_key.clone());
        let table_cmd = model
            .send_ddl_to_agent_for_selected(project_id.clone(), wt_b.clone())
            .expect("table send ddl");
        assert_eq!(
            table_cmd,
            DatabaseCommand::SendDdlToAgent {
                source_id: id.clone(),
                object_kind: DbObjectKind::Table,
                schema: Some("public".to_owned()),
                name: "orders".to_owned(),
                project_id: project_id.clone(),
                worktree_id: wt_b,
            }
        );
        assert!(matches!(
            model.generate_ddl_for_key(&table_key),
            Some(DatabaseCommand::GenerateDdl { .. })
        ));

        // DdlAgentPayload redacts credentials in both text and Debug representation.
        let payload = crate::database::DdlAgentPayload::new(
            project_id,
            wt_a,
            id,
            DbObjectKind::Table,
            Some("public".to_owned()),
            "orders".to_owned(),
            "CREATE TABLE orders (id INT); -- password=TOP_SECRET_PASS_8821",
        );
        assert!(!payload.ddl.contains("TOP_SECRET_PASS_8821"));
        assert!(!format!("{payload:?}").contains("TOP_SECRET_PASS_8821"));

        // Failure event preserves current explorer selection.
        assert_eq!(model.selected(), Some(&table_key));
    }

    #[test]
    fn mongodb_and_redis_render_engine_specific_categories_and_prod_badges() {
        let mut model = DatabaseExplorerModel::new();
        let mongo_id = DataSourceId("mongo-prod".to_owned());
        let redis_id = DataSourceId("redis-prod".to_owned());

        let mut mongo_src = sample_source("mongo-prod", "Orders Mongo");
        mongo_src.config.engine = DbEngine::MongoDb;
        mongo_src.config.port = Some(27_017);
        mongo_src.config.database = Some("orders".to_owned());

        let mut redis_src = sample_source("redis-prod", "Sessions Redis");
        redis_src.config.engine = DbEngine::Redis;
        redis_src.config.port = Some(6379);
        redis_src.config.database = Some("0".to_owned());

        model.set_sources(vec![mongo_src, redis_src]);
        model.apply_event(DatabaseEvent::SchemasLoaded {
            source_id: mongo_id.clone(),
            schemas: vec![SchemaMeta {
                name: "orders".to_owned(),
                objects_state: LoadState::NotLoaded,
            }],
        });
        model.apply_event(DatabaseEvent::SchemaObjectsLoaded {
            source_id: mongo_id.clone(),
            schema: "orders".to_owned(),
            objects: SchemaObjects {
                tables: vec![TableMeta {
                    schema: "orders".to_owned(),
                    name: "invoices".to_owned(),
                    estimated_rows: None,
                    columns_state: LoadState::NotLoaded,
                }],
                ..SchemaObjects::default()
            },
        });
        model.apply_event(DatabaseEvent::SchemasLoaded {
            source_id: redis_id.clone(),
            schemas: vec![SchemaMeta {
                name: "db0".to_owned(),
                objects_state: LoadState::NotLoaded,
            }],
        });
        model.apply_event(DatabaseEvent::SchemaObjectsLoaded {
            source_id: redis_id.clone(),
            schema: "db0".to_owned(),
            objects: SchemaObjects {
                tables: vec![TableMeta {
                    schema: "db0".to_owned(),
                    name: "session:42".to_owned(),
                    estimated_rows: None,
                    columns_state: LoadState::NotLoaded,
                }],
                ..SchemaObjects::default()
            },
        });

        drop(model.expand_node(&DbNodeKey::DataSource(mongo_id.clone())));
        drop(model.expand_node(&DbNodeKey::Schema(mongo_id, "orders".to_owned())));
        drop(model.expand_node(&DbNodeKey::DataSource(redis_id.clone())));
        drop(model.expand_node(&DbNodeKey::Schema(redis_id, "db0".to_owned())));

        let labels: Vec<&str> = model
            .visible_rows()
            .iter()
            .map(|r| r.label.as_str())
            .collect();
        assert!(labels.contains(&"Collections"));
        assert!(labels.contains(&"Indexes"));
        assert!(labels.contains(&"Keys"));
        assert!(!labels.contains(&"Sequences"));
        assert!(!labels.contains(&"Functions"));
    }
}
