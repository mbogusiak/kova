//! Database & Schema Explorer domain contracts, connection models, and UI views (`KOVA-067`).
//!
//! All state models in [`explorer`] and [`add_source_modal`] are headless Rust structures
//! decoupled from I/O drivers via [`DatabaseCommand`] / [`DatabaseCommandSink`] and
//! [`DatabaseEvent`].

pub mod add_source_modal;
pub mod explorer;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

pub use add_source_modal::{
    AddDataSourceModal, AddSourceField, AddSourceKeyOutcome, AddSourceTab, ModalMode,
    TestConnectionState,
};
pub use explorer::{
    DB_FILTER_BAR_HEIGHT_PX, DB_ROW_HEIGHT_PX, DB_TREE_INDENT_PX, DatabaseExplorerModel,
    DbCategoryKind, DbNodeKey, DbTreeKeyOutcome, DbTreeRow, DbTreeRowKind, PlaceholderKind,
};

/// Unique identifier for a configured data source (`UUID` v4 or stable slug).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DataSourceId(pub String);

impl DataSourceId {
    /// Returns the raw string identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Supported SQL database engines selectable in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DbEngine {
    /// `PostgreSQL` (default port `5432`).
    #[default]
    PostgreSql,
    /// `MySQL` 8+ (default port `3306`).
    MySql,
    /// `MariaDB` 10+ (default port `3306`).
    MariaDb,
    /// Embedded `SQLite` database file or `:memory:`.
    Sqlite,
}

impl DbEngine {
    /// All database engines in selector display order.
    pub const ALL: [Self; 4] = [Self::PostgreSql, Self::MySql, Self::MariaDb, Self::Sqlite];

    /// Human-readable engine name.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::PostgreSql => "PostgreSQL",
            Self::MySql => "MySQL",
            Self::MariaDb => "MariaDB",
            Self::Sqlite => "SQLite",
        }
    }

    /// URL scheme prefix used for connection URI previews.
    #[must_use]
    pub const fn url_scheme(self) -> &'static str {
        match self {
            Self::PostgreSql => "postgresql",
            Self::MySql => "mysql",
            Self::MariaDb => "mariadb",
            Self::Sqlite => "sqlite",
        }
    }

    /// Default TCP port for network engines, or `None` for file-based engines.
    #[must_use]
    pub const fn default_port(self) -> Option<u16> {
        match self {
            Self::PostgreSql => Some(5432),
            Self::MySql | Self::MariaDb => Some(3306),
            Self::Sqlite => None,
        }
    }

    /// Default schema name assumed when none is specified explicitly.
    #[must_use]
    pub const fn default_schema(self) -> Option<&'static str> {
        match self {
            Self::PostgreSql => Some("public"),
            Self::Sqlite => Some("main"),
            Self::MySql | Self::MariaDb => None,
        }
    }

    /// Returns `true` for file-based engines (`SQLite`).
    #[must_use]
    pub const fn is_file_based(self) -> bool {
        matches!(self, Self::Sqlite)
    }

    /// Quotes an identifier according to the dialect's SQL identifier rules.
    #[must_use]
    pub fn quote_ident(self, ident: &str) -> String {
        match self {
            Self::PostgreSql | Self::Sqlite => format!("\"{}\"", ident.replace('"', "\"\"")),
            Self::MySql | Self::MariaDb => format!("`{}`", ident.replace('`', "``")),
        }
    }

    /// Formats a possibly schema-qualified object name using dialect identifier quoting.
    #[must_use]
    pub fn format_qualified_name(self, schema: Option<&str>, name: &str) -> String {
        match schema.filter(|s| !s.is_empty()) {
            Some(schema_name) => {
                format!(
                    "{}.{}",
                    self.quote_ident(schema_name),
                    self.quote_ident(name)
                )
            }
            None => self.quote_ident(name),
        }
    }

    /// Converts from `kova_config::DatabaseDialect`.
    #[must_use]
    pub const fn from_dialect(dialect: kova_config::DatabaseDialect) -> Self {
        match dialect {
            kova_config::DatabaseDialect::Postgres => Self::PostgreSql,
            kova_config::DatabaseDialect::MySql => Self::MySql,
            kova_config::DatabaseDialect::MariaDb => Self::MariaDb,
            kova_config::DatabaseDialect::Sqlite => Self::Sqlite,
        }
    }

    /// Converts to `kova_config::DatabaseDialect`.
    #[must_use]
    pub const fn to_dialect(self) -> kova_config::DatabaseDialect {
        match self {
            Self::PostgreSql => kova_config::DatabaseDialect::Postgres,
            Self::MySql => kova_config::DatabaseDialect::MySql,
            Self::MariaDb => kova_config::DatabaseDialect::MariaDb,
            Self::Sqlite => kova_config::DatabaseDialect::Sqlite,
        }
    }
}

/// Environment tag classifying a data source (`None`, `Dev`, `Staging`, `Prod`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EnvironmentTag {
    /// No environment classification.
    #[default]
    None,
    /// Development environment.
    Dev,
    /// Staging / pre-production environment.
    Staging,
    /// Production environment (shows safety cues in UI).
    Prod,
}

impl EnvironmentTag {
    /// All environment variants in selector order.
    pub const ALL: [Self; 4] = [Self::None, Self::Dev, Self::Staging, Self::Prod];

    /// Display label used in selectors.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Dev => "Dev",
            Self::Staging => "Staging",
            Self::Prod => "Prod",
        }
    }

    /// Short uppercase pill label shown beside a data source row.
    #[must_use]
    pub const fn short_badge(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Dev => Some("DEV"),
            Self::Staging => Some("STG"),
            Self::Prod => Some("PROD"),
        }
    }
}

/// TLS/SSL verification mode for network database connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SslMode {
    /// Plaintext TCP without TLS.
    Disable,
    /// Attempt TLS if supported by the server.
    #[default]
    Prefer,
    /// Require TLS without certificate verification.
    Require,
    /// Require TLS and verify server certificate against trusted CA.
    VerifyCa,
    /// Require TLS and verify both CA chain and server hostname.
    VerifyFull,
}

impl SslMode {
    /// All SSL modes in selector order.
    pub const ALL: [Self; 5] = [
        Self::Disable,
        Self::Prefer,
        Self::Require,
        Self::VerifyCa,
        Self::VerifyFull,
    ];

    /// Human-readable label shown in `SelectInput`.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Disable => "Disable",
            Self::Prefer => "Prefer",
            Self::Require => "Require",
            Self::VerifyCa => "Verify-CA",
            Self::VerifyFull => "Verify-Full",
        }
    }

    /// Query parameter value used in URL previews.
    #[must_use]
    pub const fn url_param(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }
}

/// TLS/SSL configuration attached to a [`DataSourceConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SslConfig {
    /// Requested TLS verification mode.
    pub mode: SslMode,
    /// Optional path to a PEM CA certificate bundle.
    pub ca_cert: Option<PathBuf>,
    /// Optional path to a PEM client certificate.
    pub client_cert: Option<PathBuf>,
    /// Optional path to a PEM client private key.
    pub client_key: Option<PathBuf>,
}

/// Authentication method used for `OpenSSH` tunneling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SshAuthMethod {
    /// Private key file (`PEM` / `OpenSSH`).
    #[default]
    KeyPair,
    /// System `SSH_AUTH_SOCK` agent.
    Agent,
    /// Interactive password authentication.
    Password,
}

impl SshAuthMethod {
    /// All SSH auth methods in selector order.
    pub const ALL: [Self; 3] = [Self::KeyPair, Self::Agent, Self::Password];

    /// Human-readable label shown in `SelectInput`.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::KeyPair => "Key Pair (PEM / OpenSSH)",
            Self::Agent => "SSH Agent",
            Self::Password => "Password",
        }
    }
}

/// SSH tunnel configuration attached to a [`DataSourceConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTunnelConfig {
    /// Whether SSH tunneling is enabled.
    pub enabled: bool,
    /// SSH bastion host.
    pub host: String,
    /// SSH bastion port (default `22`).
    pub port: u16,
    /// SSH login username.
    pub username: String,
    /// Authentication strategy.
    pub auth_method: SshAuthMethod,
    /// Optional private key path when `auth_method == KeyPair`.
    pub private_key_path: Option<PathBuf>,
}

impl Default for SshTunnelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: 22,
            username: String::new(),
            auth_method: SshAuthMethod::KeyPair,
            private_key_path: None,
        }
    }
}

/// Strategy for storing or prompting for passwords.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PasswordStorage {
    /// Persist secrets in the OS keychain.
    #[default]
    Keychain,
    /// Keep secrets in memory for the current IDE session only.
    SessionOnly,
    /// Prompt on every connection (`Ask every time`).
    Prompt,
}

impl PasswordStorage {
    /// All storage options in selector order.
    pub const ALL: [Self; 3] = [Self::Keychain, Self::SessionOnly, Self::Prompt];

    /// Human-readable label shown in the modal.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Keychain => "Save in OS Keychain",
            Self::SessionOnly => "Remember for session",
            Self::Prompt => "Ask every time",
        }
    }
}

/// Non-secret reference describing where credentials for a data source are stored.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SecretRef {
    /// Stored in the OS keychain under the given data source ID.
    Keychain(DataSourceId),
    /// Kept only in process memory for the active session.
    SessionOnly,
    /// Prompted interactively on connect.
    Prompt,
}

/// Serializable, password-free configuration of a database connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataSourceConfig {
    /// Stable data source identifier.
    pub id: DataSourceId,
    /// User-facing display name.
    pub name: String,
    /// Database engine / dialect.
    pub engine: DbEngine,
    /// Network host (for PostgreSQL / MySQL / MariaDB).
    pub host: Option<String>,
    /// TCP port (for PostgreSQL / MySQL / MariaDB).
    pub port: Option<u16>,
    /// Target database / catalog name.
    pub database: Option<String>,
    /// Database file path or `:memory:` (for SQLite).
    pub file_path: Option<PathBuf>,
    /// Login username.
    pub username: Option<String>,
    /// Environment safety tag.
    pub environment: EnvironmentTag,
    /// Read-only protection flag (blocks data mutations in grid/session).
    pub read_only: bool,
    /// TLS / SSL configuration.
    pub ssl: SslConfig,
    /// Optional SSH tunnel configuration.
    pub ssh: SshTunnelConfig,
    /// Password persistence policy.
    pub password_storage: PasswordStorage,
    /// Non-secret credential locator.
    pub secret_ref: SecretRef,
}

impl DataSourceConfig {
    /// Builds a password-free preview URI for display in tooltips and the modal footer.
    #[must_use]
    pub fn preview_url(&self) -> String {
        if self.engine.is_file_based() {
            let path = self
                .file_path
                .as_deref()
                .map_or_else(String::new, |p| p.display().to_string());
            let trimmed = path.trim();
            if trimmed.is_empty() {
                return "sqlite://<select-database-file>".to_owned();
            }
            if trimmed == ":memory:" {
                return "sqlite://:memory:".to_owned();
            }
            return format!("sqlite://{trimmed}");
        }

        let host = self
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .unwrap_or("localhost");
        let port = self
            .port
            .or_else(|| self.engine.default_port())
            .unwrap_or(5432);
        let user_prefix = self
            .username
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map_or_else(String::new, |u| format!("{u}@"));
        let db_suffix = self
            .database
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map_or_else(String::new, |d| format!("/{d}"));
        let ssl_query = if self.ssl.mode == SslMode::Prefer {
            String::new()
        } else {
            format!("?sslmode={}", self.ssl.mode.url_param())
        };
        format!(
            "{}://{user_prefix}{host}:{port}{db_suffix}{ssl_query}",
            self.engine.url_scheme()
        )
    }

    /// Returns a readable label falling back to `database@host` or the SQLite filename.
    #[must_use]
    pub fn effective_name(&self) -> String {
        let trimmed = self.name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
        if self.engine.is_file_based() {
            return self
                .file_path
                .as_deref()
                .and_then(|p| p.file_name().or(Some(p.as_os_str())))
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "sqlite".to_owned());
        }
        let host = self
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .unwrap_or("localhost");
        match self
            .database
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            Some(db) => format!("{db}@{host}"),
            None => host.to_owned(),
        }
    }
}

/// Sensitive credentials separated from [`DataSourceConfig`] so secrets never enter `toml` or logs.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DataSourceSecrets {
    /// Database login password, if provided.
    pub password: Option<String>,
    /// SSH password when `SshAuthMethod::Password` is used.
    pub ssh_password: Option<String>,
    /// SSH private-key passphrase when `SshAuthMethod::KeyPair` is used.
    pub ssh_passphrase: Option<String>,
}

impl DataSourceSecrets {
    /// Returns `true` when all secret fields are absent or empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.password.as_deref().is_none_or(str::is_empty)
            && self.ssh_password.as_deref().is_none_or(str::is_empty)
            && self.ssh_passphrase.as_deref().is_none_or(str::is_empty)
    }
}

impl fmt::Debug for DataSourceSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataSourceSecrets")
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field(
                "ssh_password",
                &self.ssh_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "ssh_passphrase",
                &self.ssh_passphrase.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Live connection state of a data source shown as a status dot in the explorer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionStatus {
    /// Idle / disconnected.
    #[default]
    Disconnected,
    /// Opening connection or refreshing metadata.
    Connecting,
    /// Active connection with optional server version banner.
    Connected {
        /// Version string reported by the database server (e.g. `"PostgreSQL 16.4"`).
        server_version: Option<String>,
    },
    /// Connection or introspection failed.
    Error(String),
}

/// Lazy load lifecycle for child metadata in the schema tree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LoadState<T> {
    /// Children have not been introspected yet.
    #[default]
    NotLoaded,
    /// Background introspection is in progress.
    Loading,
    /// Metadata loaded successfully.
    Loaded(T),
    /// Metadata load failed with an error message.
    Error(String),
}

/// Outgoing foreign key target attached to a [`ColumnMeta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyRef {
    /// Optional constraint name.
    pub constraint_name: Option<String>,
    /// Target schema name.
    pub target_schema: String,
    /// Target table name.
    pub target_table: String,
    /// Target column name.
    pub target_column: String,
    /// Optional `ON DELETE` action (e.g. `CASCADE`).
    pub on_delete: Option<String>,
    /// Optional `ON UPDATE` action.
    pub on_update: Option<String>,
}

impl ForeignKeyRef {
    /// Formats a tooltip description such as `FK -> public.customers(id) ON DELETE CASCADE`.
    #[must_use]
    pub fn tooltip_label(&self) -> String {
        let mut out = if self.target_schema.is_empty() {
            format!("FK → {}({})", self.target_table, self.target_column)
        } else {
            format!(
                "FK → {}.{}({})",
                self.target_schema, self.target_table, self.target_column
            )
        };
        if let Some(action) = &self.on_delete {
            out.push_str(" ON DELETE ");
            out.push_str(action);
        }
        if let Some(action) = &self.on_update {
            out.push_str(" ON UPDATE ");
            out.push_str(action);
        }
        out
    }
}

/// Metadata of a table or view column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    /// Column name.
    pub name: String,
    /// Dialect data type string (e.g. `uuid`, `varchar(32)`).
    pub data_type: String,
    /// Whether `NULL` is allowed.
    pub nullable: bool,
    /// Whether this column participates in the primary key.
    pub is_primary_key: bool,
    /// Foreign key target, if any.
    pub foreign_key: Option<ForeignKeyRef>,
    /// Default SQL expression, if any.
    pub default_expr: Option<String>,
    /// 1-based ordinal position.
    pub ordinal_position: u32,
}

/// Metadata of a database table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableMeta {
    /// Owning schema name.
    pub schema: String,
    /// Table name.
    pub name: String,
    /// Estimated row count from catalog statistics.
    pub estimated_rows: Option<u64>,
    /// Lazy column load state.
    pub columns_state: LoadState<Vec<ColumnMeta>>,
}

/// Metadata of a database view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewMeta {
    /// Owning schema name.
    pub schema: String,
    /// View name.
    pub name: String,
    /// Lazy column load state.
    pub columns_state: LoadState<Vec<ColumnMeta>>,
}

/// Metadata of a database index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexMeta {
    /// Owning schema name.
    pub schema: String,
    /// Index name.
    pub name: String,
    /// Indexed table name.
    pub table_name: String,
    /// Whether the index enforces uniqueness.
    pub is_unique: bool,
    /// Whether the index backs the primary key.
    pub is_primary: bool,
    /// Access method (e.g. `btree`, `gin`).
    pub method: Option<String>,
    /// Indexed column names in key order.
    pub columns: Vec<String>,
}

/// Metadata of a database sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceMeta {
    /// Owning schema name.
    pub schema: String,
    /// Sequence name.
    pub name: String,
    /// Value type (e.g. `bigint`).
    pub data_type: String,
    /// Increment step.
    pub increment_by: i64,
}

/// Metadata of a stored function or procedure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionMeta {
    /// Owning schema name.
    pub schema: String,
    /// Routine name.
    pub name: String,
    /// Argument list signature (e.g. `uuid` or `a integer, b text`).
    pub args_signature: String,
    /// Return type (e.g. `numeric` or `void`).
    pub return_type: String,
    /// `true` for stored procedures, `false` for functions.
    pub is_procedure: bool,
}

/// Introspected objects grouped inside a single schema.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SchemaObjects {
    /// Tables in the schema.
    pub tables: Vec<TableMeta>,
    /// Views in the schema.
    pub views: Vec<ViewMeta>,
    /// Indexes in the schema.
    pub indexes: Vec<IndexMeta>,
    /// Sequences in the schema.
    pub sequences: Vec<SequenceMeta>,
    /// Functions / procedures in the schema.
    pub functions: Vec<FunctionMeta>,
}

/// Metadata of a database schema or namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaMeta {
    /// Schema name.
    pub name: String,
    /// Lazy object load state.
    pub objects_state: LoadState<SchemaObjects>,
}

/// Data source summary pushed into the explorer when profiles load or change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataSourceSummary {
    /// Password-free configuration.
    pub config: DataSourceConfig,
    /// Current connection status.
    pub status: ConnectionStatus,
}

/// Kind of relational object targeted by DDL generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbObjectKind {
    /// Base table.
    Table,
    /// View.
    View,
    /// Index.
    Index,
    /// Sequence.
    Sequence,
    /// Stored function or procedure.
    Function,
}

/// Scope of an on-demand metadata refresh command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshScope {
    /// Refresh schema list of the data source.
    Source,
    /// Refresh objects inside `schema`.
    Schema(String),
    /// Refresh columns inside `table` of `schema`.
    Table {
        /// Owning schema name.
        schema: String,
        /// Target table or view name.
        table: String,
    },
}

/// Successful `Test Connection` outcome returned by the host backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionTestSuccess {
    /// Server version reported on handshake.
    pub server_version: Option<String>,
    /// Round-trip connection latency in milliseconds.
    pub latency_ms: u64,
}

/// Failed `Test Connection` outcome returned by the host backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionTestError {
    /// Concise single-line error summary.
    pub summary: String,
    /// Optional detailed diagnostic / stack trace.
    pub detail: Option<String>,
}

/// Commands emitted by the UI layer (`kova_ui`) to the async database host (`kova_app`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatabaseCommand {
    /// Persist a newly created or edited data source configuration and secrets.
    SaveDataSource {
        /// Password-free configuration.
        config: DataSourceConfig,
        /// Sensitive secrets (masked in `Debug`).
        secrets: DataSourceSecrets,
        /// `true` when editing an existing data source.
        is_edit: bool,
    },
    /// Delete a saved data source configuration and any stored secrets.
    RemoveDataSource(DataSourceId),
    /// Test connectivity for `config` + `secrets` without mutating saved pools.
    TestConnection {
        /// Monotonic request identifier for stale-reply filtering.
        request_id: u64,
        /// Candidate configuration.
        config: DataSourceConfig,
        /// Candidate credentials.
        secrets: DataSourceSecrets,
    },
    /// Cancel an in-flight connection test.
    CancelTestConnection {
        /// Request identifier passed to [`Self::TestConnection`].
        request_id: u64,
    },
    /// Open/establish a connection to `DataSourceId` and load schemas.
    Connect(DataSourceId),
    /// Close active pooled connections for `DataSourceId`.
    Disconnect(DataSourceId),
    /// Refresh metadata for a source, schema, or table.
    Refresh {
        /// Target data source.
        source_id: DataSourceId,
        /// Scope to refresh.
        scope: RefreshScope,
    },
    /// Execute `SELECT * FROM <table> LIMIT <limit>` and show results (`KOVA-069`).
    JumpToData {
        /// Target data source.
        source_id: DataSourceId,
        /// Optional schema name.
        schema: Option<String>,
        /// Target table or view name.
        table: String,
        /// Row cap (default `100`).
        limit: usize,
    },
    /// Generate a DDL script for a database object and open it in an editor `.sql` tab.
    GenerateDdl {
        /// Target data source.
        source_id: DataSourceId,
        /// Object category.
        object_kind: DbObjectKind,
        /// Optional schema name.
        schema: Option<String>,
        /// Object name.
        name: String,
    },
    /// Open or focus a SQL Query Console attached to `source_id` (`KOVA-068`).
    OpenQueryConsole {
        /// Target data source.
        source_id: DataSourceId,
        /// Optional default schema preselected for the console.
        default_schema: Option<String>,
    },
}

/// Callback delivering [`DatabaseCommand`]s from [`crate::WorkspaceShell`] off the UI thread.
pub type DatabaseCommandSink = Arc<dyn Fn(DatabaseCommand) + Send + Sync>;

/// Events delivered from the async database host back to [`crate::WorkspaceShell`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatabaseEvent {
    /// Initial or updated list of saved data sources.
    DataSourcesLoaded(Vec<DataSourceSummary>),
    /// Connection status changed for `source_id`.
    ConnectionStatusChanged {
        /// Target data source.
        source_id: DataSourceId,
        /// Updated connection status.
        status: ConnectionStatus,
    },
    /// Top-level schemas loaded for `source_id`.
    SchemasLoaded {
        /// Target data source.
        source_id: DataSourceId,
        /// Discovered schemas.
        schemas: Vec<SchemaMeta>,
    },
    /// Objects inside `schema` loaded for `source_id`.
    SchemaObjectsLoaded {
        /// Target data source.
        source_id: DataSourceId,
        /// Schema name.
        schema: String,
        /// Introspected tables, views, indexes, sequences, and functions.
        objects: SchemaObjects,
    },
    /// Columns inside `table` of `schema` loaded for `source_id`.
    TableColumnsLoaded {
        /// Target data source.
        source_id: DataSourceId,
        /// Schema name.
        schema: String,
        /// Table or view name.
        table: String,
        /// Ordered columns.
        columns: Vec<ColumnMeta>,
    },
    /// Result of a `TestConnection` request.
    TestConnectionResult {
        /// Request identifier matching [`DatabaseCommand::TestConnection`].
        request_id: u64,
        /// Connection test outcome.
        outcome: Result<ConnectionTestSuccess, ConnectionTestError>,
    },
    /// Generated DDL script ready to open in a `.sql` editor tab.
    DdlGenerated {
        /// Suggested document title (e.g. `orders.ddl.sql`).
        title: String,
        /// Generated SQL DDL text.
        sql: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pg_config() -> DataSourceConfig {
        DataSourceConfig {
            id: DataSourceId("prod-orders".to_owned()),
            name: String::new(),
            engine: DbEngine::PostgreSql,
            host: Some("10.0.1.42".to_owned()),
            port: Some(5432),
            database: Some("orders_prod".to_owned()),
            file_path: None,
            username: Some("kova_app".to_owned()),
            environment: EnvironmentTag::Prod,
            read_only: true,
            ssl: SslConfig {
                mode: SslMode::Require,
                ..SslConfig::default()
            },
            ssh: SshTunnelConfig::default(),
            password_storage: PasswordStorage::Keychain,
            secret_ref: SecretRef::Keychain(DataSourceId("prod-orders".to_owned())),
        }
    }

    #[test]
    fn engine_quote_ident_escapes_and_uses_dialect_quotes() {
        assert_eq!(DbEngine::PostgreSql.quote_ident("orders"), "\"orders\"");
        assert_eq!(DbEngine::Sqlite.quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(DbEngine::MySql.quote_ident("users"), "`users`");
        assert_eq!(DbEngine::MariaDb.quote_ident("x`y"), "`x``y`");
        assert_eq!(
            DbEngine::PostgreSql.format_qualified_name(Some("public"), "orders"),
            "\"public\".\"orders\""
        );
        assert_eq!(
            DbEngine::MySql.format_qualified_name(None, "orders"),
            "`orders`"
        );
    }

    #[test]
    fn secrets_debug_never_exposes_plaintext() {
        let secrets = DataSourceSecrets {
            password: Some("super-secret-db-pass".to_owned()),
            ssh_password: Some("ssh-secret-123".to_owned()),
            ssh_passphrase: Some("key-passphrase-xyz".to_owned()),
        };
        let rendered = format!("{secrets:?}");
        assert!(!rendered.contains("super-secret-db-pass"));
        assert!(!rendered.contains("ssh-secret-123"));
        assert!(!rendered.contains("key-passphrase-xyz"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn preview_url_and_effective_name_omit_passwords() {
        let pg = sample_pg_config();
        assert_eq!(
            pg.preview_url(),
            "postgresql://kova_app@10.0.1.42:5432/orders_prod?sslmode=require"
        );
        assert_eq!(pg.effective_name(), "orders_prod@10.0.1.42");

        let sqlite = DataSourceConfig {
            id: DataSourceId("local-sqlite".to_owned()),
            name: String::new(),
            engine: DbEngine::Sqlite,
            host: None,
            port: None,
            database: None,
            file_path: Some(PathBuf::from("/tmp/dev_orders.sqlite")),
            username: None,
            environment: EnvironmentTag::Dev,
            read_only: false,
            ssl: SslConfig::default(),
            ssh: SshTunnelConfig::default(),
            password_storage: PasswordStorage::Prompt,
            secret_ref: SecretRef::Prompt,
        };
        assert_eq!(sqlite.preview_url(), "sqlite:///tmp/dev_orders.sqlite");
        assert_eq!(sqlite.effective_name(), "dev_orders.sqlite");
    }
}
