//! Native Database Client UI contracts, Explorer, Query Console, Data Grid, and Exporters (`KOVA-067`, `KOVA-068`, `KOVA-069` / Epic E12).
//!
//! All domain models in [`explorer`], [`add_source_modal`], [`console`], [`grid`], and [`export`]
//! are headless Rust structures decoupled from I/O drivers via
//! [`DatabaseCommand`] / [`DatabaseCommandSink`] and [`DatabaseEvent`].

pub mod add_source_modal;
pub mod console;
pub mod explorer;
pub mod export;
pub mod grid;
pub mod handoff;

use std::cmp::Ordering;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

pub use kova_config::ConnectionScope;
pub use kova_core::sql_console::{QueryConsoleId, SqlDialect, TransactionMode};
use kova_core::{ProjectId, WorktreeId};
use kova_tools::db::{
    CellValue, ConnectionProfile as ConfigConnectionProfile, DatabaseDialect, DbError,
    DiscoveredProfile, PasswordStorage as ConfigPasswordStorage, QueryResultSet,
    SshAuthMethod as ConfigSshAuthMethod, SslMode as ConfigSslMode,
    TransactionMode as ToolsTransactionMode,
};

pub use add_source_modal::{
    AddDataSourceModal, AddSourceField, AddSourceKeyOutcome, AddSourceTab, ModalMode,
    TestConnectionState,
};
pub use explorer::{
    DB_FILTER_BAR_HEIGHT_PX, DB_ROW_HEIGHT_PX, DB_TREE_INDENT_PX, DatabaseExplorerModel,
    DbCategoryKind, DbNodeKey, DbTreeKeyOutcome, DbTreeRow, DbTreeRowKind, PlaceholderKind,
};
pub use export::{
    ExportDestination, ExportFormat, ExportOptions, ExportScope, NullRepr, export_csv, export_json,
    export_markdown, export_rows, export_sql_insert, export_tsv, write_export_to_path,
};
pub use grid::{
    DataGridAction, DataGridState, DatabaseResultsModel, EditBlockedReason, FilterMode,
    FilterState, GRID_HEADER_HEIGHT_PX, GRID_ROW_HEIGHT_PX, GRID_ROW_NUMBER_WIDTH_PX, GridRowRef,
    INSPECTOR_DEFAULT_WIDTH_PX, INSPECTOR_MAX_WIDTH_PX, INSPECTOR_MIN_WIDTH_PX, InsertedRow,
    InspectorMode, PAGE_SIZE_OPTIONS, PendingChanges, QueryOutcome, ResultTabState,
    SqlErrorSnippet, SqlSnippetLine, ValueInspectorState, build_dml_batch, extract_error_snippet,
    format_hex_dump, format_preview_sql, minify_json, pretty_print_json,
};
pub use handoff::{
    DEFAULT_PREVIEW_ROW_LIMIT, DbResultAgentKind, DbResultAgentPayload, DbResultAgentSink,
    build_db_result_agent_payload, redact_db_value_for_column, redact_sql_values,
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

/// Supported database engines selectable in the UI (SQL and `NoSQL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DbEngine {
    /// `PostgreSQL` (`$1, $2` placeholders, `"ident"` quotes, default port `5432`).
    #[default]
    PostgreSql,
    /// `MySQL` 8+ (`?` placeholders, `` `ident` `` quotes, default port `3306`).
    MySql,
    /// `MariaDB` 10+ (`?` placeholders, `` `ident` `` quotes, default port `3306`).
    MariaDb,
    /// Embedded `SQLite` database file or `:memory:` (`?` placeholders, `"ident"` quotes).
    Sqlite,
    /// `MongoDB` document database (default port `27017`).
    MongoDb,
    /// `Redis` in-memory key-value store (default port `6379`).
    Redis,
}

impl DbEngine {
    /// All database engines in selector display order.
    pub const ALL: [Self; 6] = [
        Self::PostgreSql,
        Self::MySql,
        Self::MariaDb,
        Self::Sqlite,
        Self::MongoDb,
        Self::Redis,
    ];

    /// Human-readable engine name.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::PostgreSql => "PostgreSQL",
            Self::MySql => "MySQL",
            Self::MariaDb => "MariaDB",
            Self::Sqlite => "SQLite",
            Self::MongoDb => "MongoDB",
            Self::Redis => "Redis",
        }
    }

    /// Short compact tag for dropdown rows and console headers.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::PostgreSql => "PG",
            Self::MySql => "MySQL",
            Self::MariaDb => "Maria",
            Self::Sqlite => "SQLite",
            Self::MongoDb => "Mongo",
            Self::Redis => "Redis",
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
            Self::MongoDb => "mongodb",
            Self::Redis => "redis",
        }
    }

    /// Default TCP port for network engines, or `None` for file-based engines.
    #[must_use]
    pub const fn default_port(self) -> Option<u16> {
        match self {
            Self::PostgreSql => Some(5432),
            Self::MySql | Self::MariaDb => Some(3306),
            Self::Sqlite => None,
            Self::MongoDb => Some(27_017),
            Self::Redis => Some(6379),
        }
    }

    /// Default schema / namespace name assumed when none is specified explicitly.
    #[must_use]
    pub const fn default_schema(self) -> Option<&'static str> {
        match self {
            Self::PostgreSql => Some("public"),
            Self::Sqlite => Some("main"),
            Self::Redis => Some("db0"),
            Self::MySql | Self::MariaDb | Self::MongoDb => None,
        }
    }

    /// Returns `true` for file-based engines (`SQLite`).
    #[must_use]
    pub const fn is_file_based(self) -> bool {
        matches!(self, Self::Sqlite)
    }

    /// Returns `true` for non-SQL engines (`MongoDB`, `Redis`).
    #[must_use]
    pub const fn is_nosql(self) -> bool {
        matches!(self, Self::MongoDb | Self::Redis)
    }

    /// Quotes an identifier according to the dialect's identifier rules.
    #[must_use]
    pub fn quote_ident(self, ident: &str) -> String {
        match self {
            Self::PostgreSql | Self::Sqlite | Self::MongoDb | Self::Redis => {
                format!("\"{}\"", ident.replace('"', "\"\""))
            }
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
    pub const fn from_dialect(dialect: DatabaseDialect) -> Self {
        match dialect {
            DatabaseDialect::Postgres => Self::PostgreSql,
            DatabaseDialect::MySql => Self::MySql,
            DatabaseDialect::MariaDb => Self::MariaDb,
            DatabaseDialect::Sqlite => Self::Sqlite,
            DatabaseDialect::MongoDb => Self::MongoDb,
            DatabaseDialect::Redis => Self::Redis,
        }
    }

    /// Converts to `kova_config::DatabaseDialect`.
    #[must_use]
    pub const fn to_dialect(self) -> DatabaseDialect {
        match self {
            Self::PostgreSql => DatabaseDialect::Postgres,
            Self::MySql => DatabaseDialect::MySql,
            Self::MariaDb => DatabaseDialect::MariaDb,
            Self::Sqlite => DatabaseDialect::Sqlite,
            Self::MongoDb => DatabaseDialect::MongoDb,
            Self::Redis => DatabaseDialect::Redis,
        }
    }

    /// Converts to the headless SQL console/completion [`SqlDialect`].
    #[must_use]
    pub const fn to_sql_dialect(self) -> SqlDialect {
        match self {
            Self::PostgreSql | Self::MongoDb | Self::Redis => SqlDialect::PostgreSql,
            Self::MySql => SqlDialect::MySql,
            Self::MariaDb => SqlDialect::MariaDb,
            Self::Sqlite => SqlDialect::Sqlite,
        }
    }

    /// Quotes an optional `schema` and `table` name according to the dialect.
    #[must_use]
    pub fn quote_qualified(self, schema: Option<&str>, table: &str) -> String {
        self.format_qualified_name(schema, table)
    }

    /// Returns the 1-based bind parameter placeholder (`$1` for PostgreSQL, `?` otherwise).
    #[must_use]
    pub fn placeholder(self, one_based_index: usize) -> String {
        match self {
            Self::PostgreSql => format!("${one_based_index}"),
            Self::MySql | Self::MariaDb | Self::Sqlite | Self::MongoDb | Self::Redis => {
                "?".to_owned()
            }
        }
    }
}

impl From<DatabaseDialect> for DbEngine {
    fn from(dialect: DatabaseDialect) -> Self {
        Self::from_dialect(dialect)
    }
}

impl From<DbEngine> for DatabaseDialect {
    fn from(engine: DbEngine) -> Self {
        engine.to_dialect()
    }
}

impl From<SqlDialect> for DbEngine {
    fn from(value: SqlDialect) -> Self {
        match value {
            SqlDialect::PostgreSql => Self::PostgreSql,
            SqlDialect::MySql => Self::MySql,
            SqlDialect::MariaDb => Self::MariaDb,
            SqlDialect::Sqlite => Self::Sqlite,
        }
    }
}

/// Converts [`TransactionMode`] (`kova_core`) into [`kova_tools::db::TransactionMode`].
#[must_use]
pub const fn to_tools_tx_mode(mode: TransactionMode) -> ToolsTransactionMode {
    match mode {
        TransactionMode::Auto => ToolsTransactionMode::Auto,
        TransactionMode::Manual => ToolsTransactionMode::Manual,
    }
}

/// Converts [`kova_tools::db::TransactionMode`] into [`TransactionMode`] (`kova_core`).
#[must_use]
pub const fn from_tools_tx_mode(mode: ToolsTransactionMode) -> TransactionMode {
    match mode {
        ToolsTransactionMode::Auto => TransactionMode::Auto,
        ToolsTransactionMode::Manual => TransactionMode::Manual,
    }
}

/// Environment safety tag classifying a data source (`None`, `Dev`, `Staging`, `Prod`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EnvironmentTag {
    /// No environment classification.
    #[default]
    None,
    /// Development environment.
    Dev,
    /// Staging / pre-production environment.
    Staging,
    /// Production environment (shows safety cues and guards DML commits).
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
        self.badge_label()
    }

    /// Returns the short uppercase badge label, or `None` when [`Self::None`].
    #[must_use]
    pub const fn badge_label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Dev => Some("DEV"),
            Self::Staging => Some("STG"),
            Self::Prod => Some("PROD"),
        }
    }

    /// Returns the explicit environment pill label (`LOCAL`, `STAGING`, `PROD`) for the
    /// left Database Explorer panel (`KOVA-107`).
    #[must_use]
    pub const fn explorer_badge_label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Dev => Some("LOCAL"),
            Self::Staging => Some("STAGING"),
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
    /// Profile visibility scope (`Global` or `Project { project_id }`, `KOVA-107`).
    pub scope: ConnectionScope,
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
    /// Returns `true` when this source enforces read-only mode (`read_only` or `PROD`).
    #[must_use]
    pub const fn effective_read_only(&self) -> bool {
        self.read_only || matches!(self.environment, EnvironmentTag::Prod)
    }

    /// Converts a password-free [`ConfigConnectionProfile`] (e.g. from `databases.toml`
    /// or auto-discovery) into a UI [`DataSourceConfig`] without attaching any secrets.
    #[must_use]
    pub fn from_connection_profile(profile: &ConfigConnectionProfile) -> Self {
        let id = DataSourceId(profile.id.clone());
        let password_storage = match profile.password_storage {
            ConfigPasswordStorage::Keychain => PasswordStorage::Keychain,
            ConfigPasswordStorage::SessionOnly => PasswordStorage::SessionOnly,
            ConfigPasswordStorage::Prompt => PasswordStorage::Prompt,
        };
        let secret_ref = match password_storage {
            PasswordStorage::Keychain => SecretRef::Keychain(id.clone()),
            PasswordStorage::SessionOnly => SecretRef::SessionOnly,
            PasswordStorage::Prompt => SecretRef::Prompt,
        };
        let ssl_mode = match profile.ssl.mode {
            ConfigSslMode::Disable => SslMode::Disable,
            ConfigSslMode::Prefer => SslMode::Prefer,
            ConfigSslMode::Require => SslMode::Require,
            ConfigSslMode::VerifyCa => SslMode::VerifyCa,
            ConfigSslMode::VerifyFull => SslMode::VerifyFull,
        };
        let ssh_auth = match profile.ssh.auth_method {
            ConfigSshAuthMethod::KeyPair => SshAuthMethod::KeyPair,
            ConfigSshAuthMethod::Agent => SshAuthMethod::Agent,
            ConfigSshAuthMethod::Password => SshAuthMethod::Password,
        };

        Self {
            id,
            name: profile.name.clone(),
            engine: DbEngine::from_dialect(profile.dialect),
            scope: profile.scope.clone(),
            host: profile.host.clone(),
            port: profile.port,
            database: profile.database.clone(),
            file_path: profile.file_path.clone(),
            username: profile.username.clone(),
            environment: EnvironmentTag::from(profile.environment),
            read_only: profile.effective_read_only(),
            ssl: SslConfig {
                mode: ssl_mode,
                ca_cert: profile.ssl.ca_cert.clone(),
                client_cert: profile.ssl.client_cert.clone(),
                client_key: profile.ssl.client_key.clone(),
            },
            ssh: SshTunnelConfig {
                enabled: profile.ssh.enabled,
                host: profile.ssh.host.clone(),
                port: profile.ssh.port,
                username: profile.ssh.username.clone(),
                auth_method: ssh_auth,
                private_key_path: profile.ssh.private_key_path.clone(),
            },
            password_storage,
            secret_ref,
        }
    }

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

impl From<kova_tools::db::EnvironmentTag> for EnvironmentTag {
    fn from(tag: kova_tools::db::EnvironmentTag) -> Self {
        match tag {
            kova_tools::db::EnvironmentTag::None => Self::None,
            kova_tools::db::EnvironmentTag::Dev => Self::Dev,
            kova_tools::db::EnvironmentTag::Staging => Self::Staging,
            kova_tools::db::EnvironmentTag::Prod => Self::Prod,
        }
    }
}

/// Typed representation of a SQL result cell in the Data Grid.
#[derive(Debug, Clone, PartialEq)]
pub enum DbValue {
    /// SQL `NULL`.
    Null,
    /// Boolean value.
    Bool(bool),
    /// Signed 64-bit integer.
    Int(i64),
    /// 64-bit floating-point number.
    Float(f64),
    /// Exact decimal string (preserves arbitrary precision and large unsigned integers).
    Decimal(String),
    /// Plain text string.
    Text(String),
    /// JSON / JSONB payload.
    Json(String),
    /// Timestamp, date, or time string.
    Timestamp(String),
    /// UUID string.
    Uuid(String),
    /// Binary `BLOB` / `BYTEA` payload.
    Bytes(Vec<u8>),
}

impl DbValue {
    /// Returns `true` when this cell is SQL `NULL`.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns `true` when this cell holds a numeric value (`Int`, `Float`, or `Decimal`).
    #[must_use]
    pub const fn is_numeric(&self) -> bool {
        matches!(self, Self::Int(_) | Self::Float(_) | Self::Decimal(_))
    }

    /// Formats a compact single-line string for display inside a grid cell.
    ///
    /// Line breaks in text and JSON values are normalized to `↵`.
    #[must_use]
    pub fn display_compact(&self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => f.to_string(),
            Self::Decimal(s) | Self::Timestamp(s) | Self::Uuid(s) => s.clone(),
            Self::Text(s) | Self::Json(s) => {
                if s.contains(['\n', '\r']) {
                    s.replace("\r\n", "↵").replace(['\n', '\r'], "↵")
                } else {
                    s.clone()
                }
            }
            Self::Bytes(bytes) => format!("[BLOB {}]", format_byte_size(bytes.len())),
        }
    }

    /// Returns the unformatted raw text representation for clipboard copy or inline editing.
    #[must_use]
    pub fn to_raw_text(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => f.to_string(),
            Self::Decimal(s)
            | Self::Text(s)
            | Self::Json(s)
            | Self::Timestamp(s)
            | Self::Uuid(s) => s.clone(),
            Self::Bytes(bytes) => encode_hex_prefixed(bytes),
        }
    }

    /// Deterministic total ordering across all [`DbValue`] variants.
    ///
    /// - `NULL` always compares `Greater` than any non-null value so `NULL` sorts last.
    /// - Numbers compare numerically (`Int`, `Float` via `f64::total_cmp`, `Decimal`).
    /// - Text/JSON/Timestamp/UUID compare lexicographically case-insensitively without allocation.
    #[must_use]
    pub fn cmp_sort(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => Ordering::Greater,
            (_, Self::Null) => Ordering::Less,
            (Self::Bool(a), Self::Bool(b)) => a.cmp(b),
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => a.total_cmp(b),
            (Self::Int(a), Self::Float(b)) => {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "cross-type Int vs Float grid sort falls back to f64 total_cmp"
                )]
                let af = *a as f64;
                af.total_cmp(b)
            }
            (Self::Float(a), Self::Int(b)) => {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "cross-type Float vs Int grid sort falls back to f64 total_cmp"
                )]
                let bf = *b as f64;
                a.total_cmp(&bf)
            }
            (Self::Decimal(a), Self::Decimal(b)) => compare_decimal_strings(a, b),
            (Self::Decimal(a), Self::Int(b)) => compare_decimal_strings(a, &b.to_string()),
            (Self::Int(a), Self::Decimal(b)) => compare_decimal_strings(&a.to_string(), b),
            (Self::Decimal(a), Self::Float(b)) => match a.trim().parse::<f64>() {
                Ok(af) => af.total_cmp(b),
                Err(_) => cmp_ignore_ascii_then_exact(a, &b.to_string()),
            },
            (Self::Float(a), Self::Decimal(b)) => match b.trim().parse::<f64>() {
                Ok(bf) => a.total_cmp(&bf),
                Err(_) => cmp_ignore_ascii_then_exact(&a.to_string(), b),
            },
            (Self::Bytes(a), Self::Bytes(b)) => a.cmp(b),
            (
                Self::Text(a) | Self::Json(a) | Self::Timestamp(a) | Self::Uuid(a),
                Self::Text(b) | Self::Json(b) | Self::Timestamp(b) | Self::Uuid(b),
            ) => cmp_ignore_ascii_then_exact(a, b),
            _ => {
                let ra = self.sort_rank();
                let rb = other.sort_rank();
                ra.cmp(&rb).then_with(|| {
                    cmp_ignore_ascii_then_exact(&self.to_raw_text(), &other.to_raw_text())
                })
            }
        }
    }

    const fn sort_rank(&self) -> u8 {
        match self {
            Self::Bool(_) => 1,
            Self::Int(_) | Self::Float(_) | Self::Decimal(_) => 2,
            Self::Timestamp(_) => 3,
            Self::Uuid(_) => 4,
            Self::Text(_) => 5,
            Self::Json(_) => 6,
            Self::Bytes(_) => 7,
            Self::Null => 8,
        }
    }

    /// Converts this UI value into a [`kova_tools::db::CellValue`] bind parameter.
    #[must_use]
    pub fn to_cell_value(&self) -> CellValue {
        match self {
            Self::Null => CellValue::Null,
            Self::Bool(b) => CellValue::Bool(*b),
            Self::Int(i) => CellValue::I64(*i),
            Self::Float(f) => CellValue::F64(*f),
            Self::Decimal(s) => CellValue::Decimal(s.clone()),
            Self::Text(s) => CellValue::Text(s.clone()),
            Self::Json(s) => CellValue::Json(s.clone()),
            Self::Timestamp(s) => CellValue::Timestamp(s.clone()),
            Self::Uuid(s) => CellValue::Uuid(s.clone()),
            Self::Bytes(b) => CellValue::Bytes(b.clone()),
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

impl From<CellValue> for DbValue {
    fn from(value: CellValue) -> Self {
        match value {
            CellValue::Null => Self::Null,
            CellValue::Bool(b) => Self::Bool(b),
            CellValue::I64(i) => Self::Int(i),
            CellValue::U64(u) => {
                i64::try_from(u).map_or_else(|_| Self::Decimal(u.to_string()), Self::Int)
            }
            CellValue::F64(f) => Self::Float(f),
            CellValue::Decimal(s) => Self::Decimal(s),
            CellValue::Text(s) => Self::Text(s),
            CellValue::Bytes(b) => Self::Bytes(b),
            CellValue::Json(s) => Self::Json(s),
            CellValue::Date(s) | CellValue::Time(s) | CellValue::Timestamp(s) => Self::Timestamp(s),
            CellValue::Uuid(s) => Self::Uuid(s),
        }
    }
}

impl fmt::Display for DbValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_compact())
    }
}

/// Column metadata displayed in the sticky grid header and used by exporters/DML builders.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent column schema capability flags (nullable, PK, FK, numeric)"
)]
pub struct GridColumnMeta {
    /// Column name or alias.
    pub name: String,
    /// Database type label (for example `uuid`, `int8`, `jsonb`, `varchar(32)`).
    pub data_type: String,
    /// Whether `NULL` is allowed by the schema.
    pub nullable: bool,
    /// Whether the column belongs to the source table's primary key.
    pub is_primary_key: bool,
    /// Whether the column has an outgoing foreign key constraint.
    pub is_foreign_key: bool,
    /// Whether values in this column should be right-aligned and formatted numerically.
    pub is_numeric: bool,
}

impl GridColumnMeta {
    /// Infers whether a SQL type name is numeric.
    #[must_use]
    pub fn infer_is_numeric(data_type: &str) -> bool {
        let lower = data_type.trim().to_ascii_lowercase();
        lower.starts_with("int")
            || lower.starts_with("smallint")
            || lower.starts_with("bigint")
            || lower.starts_with("tinyint")
            || lower.starts_with("mediumint")
            || lower.starts_with("numeric")
            || lower.starts_with("decimal")
            || lower.starts_with("float")
            || lower.starts_with("double")
            || lower.starts_with("real")
            || lower.starts_with("serial")
            || lower.starts_with("bigserial")
            || lower == "number"
            || lower == "integer"
    }
}

/// Sort direction for a column in [`SortSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SortDirection {
    /// Ascending (`A → Z`, `0 → 9`).
    Asc,
    /// Descending (`Z → A`, `9 → 0`).
    Desc,
}

impl SortDirection {
    /// Returns the indicator glyph (`▲` or `▼`).
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Asc => "▲",
            Self::Desc => "▼",
        }
    }

    /// Returns the SQL `ORDER BY` keyword.
    #[must_use]
    pub const fn sql_keyword(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }
}

/// Single column sort criterion in a multi-column sort stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    /// Zero-based column index in the result page.
    pub column_index: usize,
    /// Column name (used for server-side `ORDER BY` generation).
    pub column_name: String,
    /// Sort direction.
    pub direction: SortDirection,
}

/// Target table metadata when a result set supports safe in-place DML editing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditableTableRef {
    /// Optional owning schema name.
    pub schema: Option<String>,
    /// Target table name.
    pub table: String,
    /// Ordered primary-key column names (all must appear in the result projection).
    pub pk_columns: Vec<String>,
}

/// Indicates whether a result set can be edited in-place or why it is read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Editability {
    /// Result rows map cleanly to a single table with all primary-key columns projected.
    Editable {
        /// Target table and primary-key columns.
        target_table: EditableTableRef,
    },
    /// Editing is disabled; `reason` is shown in the `READ-ONLY` badge tooltip/notice.
    ReadOnly {
        /// Human-readable explanation.
        reason: String,
    },
}

/// Single materialized page of query results delivered to [`DataGridState`].
#[derive(Debug, Clone, PartialEq)]
pub struct ResultSetPage {
    /// Column descriptors.
    pub columns: Vec<GridColumnMeta>,
    /// Row data (`rows[r].len() == columns.len()`).
    pub rows: Vec<Vec<DbValue>>,
    /// Total number of matching rows when known (exact or estimate).
    pub total_rows: Option<u64>,
    /// Whether `total_rows` is an optimizer estimate (rendered with `~`).
    pub total_is_estimate: bool,
    /// Whether additional rows exist past the current page.
    pub has_more: bool,
    /// 1-based page number.
    pub page: usize,
    /// Page size limit.
    pub page_size: usize,
    /// Server/driver query execution duration in milliseconds.
    pub execution_ms: u64,
    /// Result transfer/materialization duration in milliseconds.
    pub fetch_ms: u64,
    /// Whether in-place DML editing is permitted for this result set.
    pub editability: Editability,
    /// Original SQL query that produced this result set.
    pub source_sql: String,
}

impl ResultSetPage {
    /// Converts a [`QueryResultSet`] from `kova_tools::db` into a [`ResultSetPage`].
    #[must_use]
    pub fn from_query_result_set(
        result: QueryResultSet,
        page: usize,
        page_size: usize,
        fetch_ms: u64,
        source_sql: String,
        editability: Editability,
    ) -> Self {
        let columns: Vec<GridColumnMeta> = result
            .columns
            .into_iter()
            .map(|c| {
                let is_numeric = GridColumnMeta::infer_is_numeric(&c.type_name);
                GridColumnMeta {
                    name: c.name,
                    data_type: c.type_name,
                    nullable: c.nullable,
                    is_primary_key: c.is_primary_key,
                    is_foreign_key: false,
                    is_numeric,
                }
            })
            .collect();
        let effective_page_size = page_size.max(1);
        let mut rows: Vec<Vec<DbValue>> = result
            .rows
            .into_iter()
            .map(|r| r.into_iter().map(DbValue::from).collect())
            .collect();
        let trimmed_by_page_size = rows.len() > effective_page_size;
        if trimmed_by_page_size {
            rows.truncate(effective_page_size);
        }
        let has_more = result.truncated || trimmed_by_page_size;
        let total_rows = if !has_more && page <= 1 {
            Some(rows.len() as u64)
        } else {
            None
        };
        Self {
            columns,
            rows,
            total_rows,
            total_is_estimate: false,
            has_more,
            page: page.max(1),
            page_size: effective_page_size,
            execution_ms: result.execution_time_ms,
            fetch_ms,
            editability,
            source_sql,
        }
    }
}

/// Kind of DML statement in a [`ParameterizedStatement`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DmlKind {
    /// `UPDATE ... SET ... WHERE ...`
    Update,
    /// `INSERT INTO ... (...) VALUES (...)`
    Insert,
    /// `DELETE FROM ... WHERE ...`
    Delete,
}

/// Strongly typed bind parameter passed alongside SQL placeholders (`$1` or `?`).
#[derive(Debug, Clone, PartialEq)]
pub enum SqlParam {
    /// SQL `NULL`.
    Null,
    /// Boolean value.
    Bool(bool),
    /// Signed 64-bit integer.
    Int(i64),
    /// 64-bit float.
    Float(f64),
    /// Exact decimal string.
    Decimal(String),
    /// Text string.
    Text(String),
    /// JSON payload.
    Json(String),
    /// Timestamp/date/time string.
    Timestamp(String),
    /// UUID string.
    Uuid(String),
    /// Binary bytes.
    Bytes(Vec<u8>),
}

impl SqlParam {
    /// Formats a safe preview representation of this bind parameter for `Preview SQL`.
    #[must_use]
    pub fn format_preview(&self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => f.to_string(),
            Self::Decimal(s) => s.clone(),
            Self::Text(s) | Self::Json(s) | Self::Timestamp(s) | Self::Uuid(s) => {
                let truncated = if s.chars().count() > 64 {
                    let prefix: String = s.chars().take(63).collect();
                    format!("{prefix}…")
                } else {
                    s.clone()
                };
                format!("'{}'", truncated.replace('\'', "''"))
            }
            Self::Bytes(b) => format!("<{} bytes>", b.len()),
        }
    }

    /// Converts this parameter to [`kova_tools::db::CellValue`].
    #[must_use]
    pub fn to_cell_value(&self) -> CellValue {
        match self {
            Self::Null => CellValue::Null,
            Self::Bool(b) => CellValue::Bool(*b),
            Self::Int(i) => CellValue::I64(*i),
            Self::Float(f) => CellValue::F64(*f),
            Self::Decimal(s) => CellValue::Decimal(s.clone()),
            Self::Text(s) => CellValue::Text(s.clone()),
            Self::Json(s) => CellValue::Json(s.clone()),
            Self::Timestamp(s) => CellValue::Timestamp(s.clone()),
            Self::Uuid(s) => CellValue::Uuid(s.clone()),
            Self::Bytes(b) => CellValue::Bytes(b.clone()),
        }
    }
}

impl From<&DbValue> for SqlParam {
    fn from(value: &DbValue) -> Self {
        match value {
            DbValue::Null => Self::Null,
            DbValue::Bool(b) => Self::Bool(*b),
            DbValue::Int(i) => Self::Int(*i),
            DbValue::Float(f) => Self::Float(*f),
            DbValue::Decimal(s) => Self::Decimal(s.clone()),
            DbValue::Text(s) => Self::Text(s.clone()),
            DbValue::Json(s) => Self::Json(s.clone()),
            DbValue::Timestamp(s) => Self::Timestamp(s.clone()),
            DbValue::Uuid(s) => Self::Uuid(s.clone()),
            DbValue::Bytes(b) => Self::Bytes(b.clone()),
        }
    }
}

/// Parameterized DML statement with zero string interpolation of user values.
#[derive(Debug, Clone, PartialEq)]
pub struct ParameterizedStatement {
    /// DML operation kind.
    pub kind: DmlKind,
    /// SQL text containing only dialect placeholders (`$1, $2` or `?`).
    pub sql: String,
    /// Ordered bind parameters matching the placeholders in `sql`.
    pub params: Vec<SqlParam>,
}

impl ParameterizedStatement {
    /// Converts this statement into [`kova_tools::db::ParameterizedStatement`] for host execution.
    #[must_use]
    pub fn to_tool_statement(&self) -> kova_tools::db::ParameterizedStatement {
        kova_tools::db::ParameterizedStatement {
            sql: self.sql.clone(),
            params: self.params.iter().map(SqlParam::to_cell_value).collect(),
        }
    }
}

/// Structured SQL execution error displayed in the error banner and snippet viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlErrorInfo {
    /// Human-readable driver/server error message.
    pub message: String,
    /// Optional SQLSTATE or vendor error code (e.g. `42601` or `1064`).
    pub sql_state: Option<String>,
    /// 1-based line number in `source_sql`, when reported by the engine.
    pub line: Option<usize>,
    /// 1-based column number in `source_sql`, when reported by the engine.
    pub column: Option<usize>,
    /// 1-based character offset in `source_sql` (used to derive `(line, column)` when absent).
    pub position_char: Option<usize>,
    /// Optional server hint (e.g. PostgreSQL `HINT: Perhaps you meant "FROM"?`).
    pub hint: Option<String>,
    /// Optional extended server detail.
    pub detail: Option<String>,
    /// SQL text that failed.
    pub source_sql: String,
    /// Elapsed execution time in milliseconds prior to failure.
    pub execution_ms: u64,
}

impl SqlErrorInfo {
    /// Maps a [`DbError`] returned by `kova_tools::db` into [`SqlErrorInfo`].
    ///
    /// Automatically derives `(line, column)` from `position_char` when the driver
    /// supplies only a 1-based character offset.
    #[must_use]
    pub fn from_db_error(err: &DbError, source_sql: String, execution_ms: u64) -> Self {
        match err {
            DbError::QueryFailed {
                message,
                sql_state,
                line,
                column,
                position,
                hint,
                detail,
            } => {
                let mut line = line.map(|v| v as usize);
                let mut column = column.map(|v| v as usize);
                let position_char = position.map(|v| v as usize);
                if (line.is_none() || column.is_none())
                    && let Some(pos) = position_char
                {
                    let (derived_line, derived_col) = line_col_from_char_pos(&source_sql, pos);
                    if line.is_none() {
                        line = Some(derived_line);
                    }
                    if column.is_none() {
                        column = Some(derived_col);
                    }
                }
                Self {
                    message: message.clone(),
                    sql_state: sql_state.clone(),
                    line,
                    column,
                    position_char,
                    hint: hint.clone(),
                    detail: detail.clone(),
                    source_sql,
                    execution_ms,
                }
            }
            other => Self {
                message: other.to_string(),
                sql_state: None,
                line: None,
                column: None,
                position_char: None,
                hint: None,
                detail: None,
                source_sql,
                execution_ms,
            },
        }
    }

    /// Resolves the effective 1-based `(line, column)` pair, deriving it from `position_char`
    /// if `line` or `column` is missing.
    #[must_use]
    pub fn resolved_line_col(&self) -> (Option<usize>, Option<usize>) {
        match (self.line, self.column, self.position_char) {
            (Some(l), Some(c), _) => (Some(l), Some(c)),
            (line, col, Some(pos)) if !self.source_sql.is_empty() => {
                let (dl, dc) = line_col_from_char_pos(&self.source_sql, pos);
                (Some(line.unwrap_or(dl)), Some(col.unwrap_or(dc)))
            }
            (line, col, _) => (line, col),
        }
    }

    /// Formats a comprehensive diagnostic summary for `Copy Error`.
    #[must_use]
    pub fn format_copy_text(&self) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        if let Some(code) = &self.sql_state {
            let _ = write!(out, "[SQLSTATE {code}] ");
        }
        out.push_str(&self.message);
        let (line, col) = self.resolved_line_col();
        if let Some(l) = line {
            match col {
                Some(c) => {
                    let _ = write!(out, "\nLocation: Ln {l}, Col {c}");
                }
                None => {
                    let _ = write!(out, "\nLocation: Ln {l}");
                }
            }
        }
        if let Some(hint) = &self.hint {
            let _ = write!(out, "\nHint: {hint}");
        }
        if let Some(detail) = &self.detail {
            let _ = write!(out, "\nDetail: {detail}");
        }
        if !self.source_sql.trim().is_empty() {
            out.push_str("\n\nSQL:\n");
            out.push_str(&self.source_sql);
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

/// Non-secret database profile discovered from project files (`KOVA-107`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDataSource {
    /// Relative path to the configuration file (e.g. `docker-compose.yml`).
    pub source_file: PathBuf,
    /// Docker Compose service name or Spring profile label.
    pub service: String,
    /// Password-free, project-scoped data source configuration.
    pub config: DataSourceConfig,
}

impl From<DiscoveredProfile> for DiscoveredDataSource {
    fn from(discovered: DiscoveredProfile) -> Self {
        Self {
            source_file: discovered.source_file,
            service: discovered.service,
            config: DataSourceConfig::from_connection_profile(&discovered.profile),
        }
    }
}

/// Kind of relational object targeted by DDL generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbObjectKind {
    /// Schema / namespace (`KOVA-107`).
    Schema,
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

/// Sanitized DDL handoff payload routed from the Database Explorer to the active
/// worktree's agent (`KOVA-107`).
#[derive(Clone, PartialEq, Eq)]
pub struct DdlAgentPayload {
    /// Owning project captured when the action was triggered.
    pub project_id: ProjectId,
    /// Target worktree captured when the action was triggered (never re-read after async wait).
    pub worktree_id: WorktreeId,
    /// Active data source identifier.
    pub source_id: DataSourceId,
    /// Kind of selected database object.
    pub object_kind: DbObjectKind,
    /// Optional schema name.
    pub schema: Option<String>,
    /// Selected object name.
    pub name: String,
    /// Redacted DDL SQL text (never contains passwords, tokens, or credentials).
    pub ddl: String,
}

impl DdlAgentPayload {
    /// Builds a [`DdlAgentPayload`] with sensitive credential patterns redacted from `ddl`.
    #[must_use]
    pub fn new(
        project_id: ProjectId,
        worktree_id: WorktreeId,
        source_id: DataSourceId,
        object_kind: DbObjectKind,
        schema: Option<String>,
        name: String,
        ddl: &str,
    ) -> Self {
        Self {
            project_id,
            worktree_id,
            source_id,
            object_kind,
            schema,
            name,
            ddl: kova_config::redact_sensitive_text(ddl),
        }
    }
}

impl fmt::Debug for DdlAgentPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DdlAgentPayload")
            .field("project_id", &self.project_id)
            .field("worktree_id", &self.worktree_id)
            .field("source_id", &self.source_id)
            .field("object_kind", &self.object_kind)
            .field("schema", &self.schema)
            .field("name", &self.name)
            .field("ddl_len", &self.ddl.len())
            .finish()
    }
}

/// Callback routing a [`DdlAgentPayload`] to the target worktree's agent (`KOVA-107`).
pub type DdlAgentSink = Arc<dyn Fn(DdlAgentPayload) -> Result<(), String> + Send + Sync>;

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

/// Summary returned when a DML edit batch commits cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmlCommitSuccess {
    /// Total number of rows modified/inserted/deleted.
    pub affected_rows: u64,
    /// Server execution time in milliseconds.
    pub execution_ms: u64,
    /// Confirmation message for the status banner/toast.
    pub message: String,
}

/// Commands emitted by the UI layer (`kova_ui`) to the async database host (`kova_app`).
#[derive(Debug, Clone, PartialEq)]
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
    /// Execute `SELECT * FROM <table> LIMIT <limit>` and show results (`KOVA-067` → `KOVA-069`).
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
    /// Resolve DDL for the selected object from `source_id` and route it to the agent
    /// bound to `(project_id, worktree_id)` (`KOVA-107`).
    SendDdlToAgent {
        /// Target data source.
        source_id: DataSourceId,
        /// Object category.
        object_kind: DbObjectKind,
        /// Optional schema name.
        schema: Option<String>,
        /// Object name.
        name: String,
        /// Snapshot of the active `ProjectId` when the action was invoked.
        project_id: ProjectId,
        /// Snapshot of the active `WorktreeId` when the action was invoked.
        worktree_id: WorktreeId,
    },
    /// Persist the remembered data source selection for `project_id` without copying
    /// or mutating credentials (`KOVA-107`).
    SelectProjectDataSource {
        /// Owning project identifier.
        project_id: ProjectId,
        /// Selected data source ID, or `None` to clear.
        source_id: Option<DataSourceId>,
    },
    /// Open or focus a SQL Query Console attached to `source_id` (`KOVA-068`).
    OpenQueryConsole {
        /// Target data source.
        source_id: DataSourceId,
        /// Optional default schema preselected for the console.
        default_schema: Option<String>,
    },
    /// Execute a SQL query or statement batch from a Query Console (`KOVA-068`, `KOVA-109`).
    ExecuteSql {
        /// Owning Query Console identifier.
        console_id: QueryConsoleId,
        /// Monotonic execution identifier used to correlate events and cancel requests.
        execution_id: u64,
        /// Owning worktree identifier captured at invocation time (`KOVA-109`).
        worktree_id: Option<WorktreeId>,
        /// Target data source ID.
        source_id: DataSourceId,
        /// Active schema/database name at execution time.
        schema: Option<String>,
        /// SQL statement(s) to run.
        sql: String,
        /// Active transaction commit policy.
        transaction_mode: TransactionMode,
        /// Maximum preview rows requested (`DEFAULT_PREVIEW_ROW_LIMIT = 100` by default).
        max_rows: usize,
        /// `true` when executed as an `EXPLAIN` query plan.
        is_explain: bool,
    },
    /// Switch the transaction mode of a pinned Query Console session (`KOVA-068`).
    SetTransactionMode {
        /// Target Query Console identifier.
        console_id: QueryConsoleId,
        /// Target data source ID.
        source_id: DataSourceId,
        /// New transaction commit policy.
        mode: TransactionMode,
    },
    /// Commit the open manual transaction on a Query Console session (`KOVA-068`).
    CommitTransaction {
        /// Target Query Console identifier.
        console_id: QueryConsoleId,
        /// Target data source ID.
        source_id: DataSourceId,
    },
    /// Roll back the open manual transaction on a Query Console session (`KOVA-068`).
    RollbackTransaction {
        /// Target Query Console identifier.
        console_id: QueryConsoleId,
        /// Target data source ID.
        source_id: DataSourceId,
    },
    /// Requests a paginated, optionally sorted/filtered page of results for an active query.
    FetchPage {
        /// Query tab identifier.
        query_id: u64,
        /// Target data source ID.
        source_id: DataSourceId,
        /// Unwrapped base SQL query.
        base_sql: String,
        /// 1-based page number.
        page: usize,
        /// Maximum rows per page.
        page_size: usize,
        /// Server-side `ORDER BY` specification.
        sort: Vec<SortSpec>,
        /// Optional server-side `WHERE` predicate expression.
        server_filter: Option<String>,
    },
    /// Requests cancellation of an in-flight query (`query_id`).
    CancelQuery {
        /// Identifier of the running query.
        query_id: u64,
    },
    /// Submits a batch of parameterized DML statements (`UPDATE` / `INSERT` / `DELETE`).
    SubmitChanges {
        /// Unique DML batch identifier echoed by [`DatabaseEvent::DmlBatchFinished`].
        batch_id: u64,
        /// Owning result tab query ID.
        query_id: u64,
        /// Target data source ID.
        source_id: DataSourceId,
        /// Ordered parameterized statements to execute inside a transaction.
        statements: Vec<ParameterizedStatement>,
    },
    /// Delegates streaming full-dataset export to a file on the host.
    ExportToFile {
        /// Owning result tab query ID.
        query_id: u64,
        /// Target data source ID.
        source_id: DataSourceId,
        /// Base SQL query.
        base_sql: String,
        /// Active sort order.
        sort: Vec<SortSpec>,
        /// Active server `WHERE` filter.
        server_filter: Option<String>,
        /// Target export format.
        format: ExportFormat,
        /// Destination file path chosen by the user.
        path: PathBuf,
    },
}

/// Callback delivering [`DatabaseCommand`]s from [`crate::WorkspaceShell`] off the UI thread.
pub type DatabaseCommandSink = Arc<dyn Fn(DatabaseCommand) + Send + Sync>;

/// Events delivered from the async database host back to [`crate::WorkspaceShell`].
#[derive(Debug, Clone, PartialEq)]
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
    /// Host request to open a new Query Console tab for `source_id` (`KOVA-068`).
    OpenQueryConsoleRequested {
        /// Target data source ID.
        source_id: DataSourceId,
        /// Optional initial schema.
        default_schema: Option<String>,
    },
    /// Transaction mode or open-transaction flag changed on a pinned console session (`KOVA-068`).
    TransactionStateChanged {
        /// Target Query Console identifier.
        console_id: QueryConsoleId,
        /// Active transaction mode.
        mode: TransactionMode,
        /// Whether an uncommitted transaction is currently open.
        in_transaction: bool,
    },
    /// Generated DDL script ready to open in a `.sql` editor tab.
    DdlGenerated {
        /// Suggested document title (e.g. `orders.ddl.sql`).
        title: String,
        /// Generated SQL DDL text.
        sql: String,
    },
    /// Generated DDL script ready to be routed to the captured worktree's agent (`KOVA-107`).
    DdlAgentReady {
        /// Sanitized payload containing the captured `(ProjectId, WorktreeId)` and DDL.
        payload: DdlAgentPayload,
    },
    /// Final delivery status for a [`DatabaseCommand::SendDdlToAgent`] action (`KOVA-107`).
    DdlSentToAgentResult {
        /// Owning project identifier.
        project_id: ProjectId,
        /// Target worktree identifier.
        worktree_id: WorktreeId,
        /// Data source identifier.
        source_id: DataSourceId,
        /// Target database object name.
        object_name: String,
        /// Delivery success or user-facing error message (failure preserves explorer selection).
        outcome: Result<(), String>,
    },
    /// A query started executing; creates or updates a result tab in `Loading` state.
    QueryStarted {
        /// Query execution / tab correlation ID.
        query_id: u64,
        /// Optional originating Query Console tab (`KOVA-068`).
        console_id: Option<QueryConsoleId>,
        /// Owning worktree identifier for per-worktree result routing (`KOVA-109`).
        worktree_id: Option<WorktreeId>,
        /// Display title for the result tab (e.g. `public.orders` or `Query #1`).
        tab_title: String,
        /// Data source ID.
        source_id: DataSourceId,
        /// Human-readable data source name shown in the status badge.
        source_name: String,
        /// Database dialect for SQL quoting, DML placeholders, and export.
        engine: DbEngine,
        /// Environment safety tag (`PROD` guards commits).
        environment: EnvironmentTag,
        /// SQL query text.
        sql: String,
        /// Editable table metadata when the query targets a single table with PK.
        editable_target: Option<EditableTableRef>,
        /// `true` when this result tab represents `EXPLAIN` output (`KOVA-109`).
        is_explain: bool,
    },
    /// Query returned a result set page.
    QuerySucceeded {
        /// Query correlation ID.
        query_id: u64,
        /// Materialized page of rows and metadata.
        page: ResultSetPage,
    },
    /// Non-row-returning statement (`UPDATE`/`INSERT`/`DELETE`/`DDL`) completed.
    StatementExecuted {
        /// Query correlation ID.
        query_id: u64,
        /// Number of affected rows.
        affected_rows: u64,
        /// Execution duration in milliseconds.
        execution_ms: u64,
        /// Summary status message.
        message: String,
    },
    /// Query execution failed with a structured SQL error.
    QueryFailed {
        /// Query correlation ID.
        query_id: u64,
        /// Optional originating Query Console tab (`KOVA-068`).
        console_id: Option<QueryConsoleId>,
        /// Structured error diagnostics and location.
        error: SqlErrorInfo,
    },
    /// In-flight query was cancelled by the user.
    QueryCancelled {
        /// Query correlation ID.
        query_id: u64,
        /// Elapsed milliseconds before cancellation completed.
        execution_ms: u64,
    },
    /// Result of submitting a [`DatabaseCommand::SubmitChanges`] DML batch.
    DmlBatchFinished {
        /// Batch ID from [`DatabaseCommand::SubmitChanges`].
        batch_id: u64,
        /// Owning result tab query ID.
        query_id: u64,
        /// Commit summary or SQL error (on failure, pending changes are preserved!).
        outcome: Result<DmlCommitSuccess, SqlErrorInfo>,
    },
}

/// Computes 1-based `(line, column)` from a 1-based character offset in `sql`.
#[must_use]
pub fn line_col_from_char_pos(sql: &str, pos_1based: usize) -> (usize, usize) {
    let target = pos_1based.max(1);
    let mut line = 1usize;
    let mut col = 1usize;
    for (idx, ch) in (1usize..).zip(sql.chars()) {
        if idx >= target {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Formats millisecond durations cleanly (`"14 ms"` or `"1.42 s"`).
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "millisecond durations convert cleanly to f64 seconds for UI labels"
)]
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else {
        format!("{:.2} s", ms as f64 / 1_000.0)
    }
}

/// Formats a byte count cleanly (`"128 B"`, `"4.2 KB"`, `"1.8 MB"`).
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "byte sizes convert cleanly to f64 for KB/MB display labels"
)]
pub fn format_byte_size(bytes: usize) -> String {
    if bytes < 1_024 {
        format!("{bytes} B")
    } else if bytes < 1_024 * 1_024 {
        format!("{:.1} KB", bytes as f64 / 1_024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1_024.0 * 1_024.0))
    }
}

/// Formats an unsigned integer with thousands separators (e.g. `48,210`).
#[must_use]
pub fn format_count_with_commas(value: u64) -> String {
    let s = value.to_string();
    let len = s.len();
    if len <= 3 {
        return s;
    }
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Encodes bytes as lowercase `0x...` hex text.
#[must_use]
pub fn encode_hex_prefixed(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

fn cmp_ignore_ascii_then_exact(a: &str, b: &str) -> Ordering {
    for (ca, cb) in a.chars().zip(b.chars()) {
        let la = ca.to_ascii_lowercase();
        let lb = cb.to_ascii_lowercase();
        match la.cmp(&lb) {
            Ordering::Equal => {}
            ord => return ord,
        }
    }
    a.chars()
        .count()
        .cmp(&b.chars().count())
        .then_with(|| a.cmp(b))
}

fn compare_decimal_strings(a: &str, b: &str) -> Ordering {
    let ta = a.trim();
    let tb = b.trim();
    match (ta.parse::<f64>(), tb.parse::<f64>()) {
        (Ok(fa), Ok(fb)) if fa.is_finite() && fb.is_finite() => {
            let ord = fa.total_cmp(&fb);
            if ord != Ordering::Equal {
                return ord;
            }
            // Break ties for huge precision decimals where f64 loses low digits.
            compare_exact_decimal_str(ta, tb)
        }
        _ => compare_exact_decimal_str(ta, tb),
    }
}

fn compare_exact_decimal_str(a: &str, b: &str) -> Ordering {
    let (neg_a, abs_a) = match a.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, a.strip_prefix('+').unwrap_or(a)),
    };
    let (neg_b, abs_b) = match b.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, b.strip_prefix('+').unwrap_or(b)),
    };
    let cmp_mag = |xa: &str, xb: &str| -> Ordering {
        let (ia, fa) = xa.split_once('.').unwrap_or((xa, ""));
        let (ib, fb) = xb.split_once('.').unwrap_or((xb, ""));
        let ia = ia.trim_start_matches('0');
        let ib = ib.trim_start_matches('0');
        ia.len()
            .cmp(&ib.len())
            .then_with(|| ia.cmp(ib))
            .then_with(|| fa.trim_end_matches('0').cmp(fb.trim_end_matches('0')))
    };
    match (neg_a, neg_b) {
        (true, false) => {
            if cmp_mag(abs_a, "0") == Ordering::Equal && cmp_mag(abs_b, "0") == Ordering::Equal {
                Ordering::Equal
            } else {
                Ordering::Less
            }
        }
        (false, true) => {
            if cmp_mag(abs_a, "0") == Ordering::Equal && cmp_mag(abs_b, "0") == Ordering::Equal {
                Ordering::Equal
            } else {
                Ordering::Greater
            }
        }
        (false, false) => cmp_mag(abs_a, abs_b),
        (true, true) => cmp_mag(abs_b, abs_a),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pg_config() -> DataSourceConfig {
        DataSourceConfig {
            id: DataSourceId("prod-orders".to_owned()),
            name: String::new(),
            engine: DbEngine::PostgreSql,
            scope: ConnectionScope::Global,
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
            scope: ConnectionScope::Global,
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

    #[test]
    fn db_value_cmp_sort_handles_numbers_nulls_nan_and_text_deterministically() {
        assert_eq!(DbValue::Int(2).cmp_sort(&DbValue::Int(10)), Ordering::Less);
        assert_eq!(
            DbValue::Float(f64::NAN).cmp_sort(&DbValue::Float(1.0)),
            Ordering::Greater
        );
        assert_eq!(DbValue::Null.cmp_sort(&DbValue::Int(1)), Ordering::Greater);
        assert_eq!(DbValue::Int(1).cmp_sort(&DbValue::Null), Ordering::Less);
        assert_eq!(DbValue::Null.cmp_sort(&DbValue::Null), Ordering::Equal);
        assert_eq!(
            DbValue::Text("alpha".to_owned()).cmp_sort(&DbValue::Text("Beta".to_owned())),
            Ordering::Less
        );
        assert_eq!(
            DbValue::Decimal("99999999999999999999.01".to_owned())
                .cmp_sort(&DbValue::Decimal("99999999999999999999.02".to_owned())),
            Ordering::Less
        );
    }

    #[test]
    fn lossless_cell_value_conversion_preserves_large_u64_and_temporal_values() {
        let big = u64::MAX;
        let converted = DbValue::from(CellValue::U64(big));
        assert_eq!(converted, DbValue::Decimal(big.to_string()));

        let small = DbValue::from(CellValue::U64(42));
        assert_eq!(small, DbValue::Int(42));

        assert_eq!(
            DbValue::from(CellValue::Date("2026-12-01".to_owned())),
            DbValue::Timestamp("2026-12-01".to_owned())
        );
        assert_eq!(
            DbValue::from(CellValue::Time("20:05:00".to_owned())),
            DbValue::Timestamp("20:05:00".to_owned())
        );
    }

    #[test]
    fn error_mapping_derives_line_and_column_from_position() {
        let err = DbError::QueryFailed {
            message: "syntax error at or near \"FORM\"".to_owned(),
            sql_state: Some("42601".to_owned()),
            line: None,
            column: None,
            position: Some(15),
            hint: Some("Perhaps you meant \"FROM\"?".to_owned()),
            detail: None,
        };
        let sql = "SELECT *\nFROM orders\nWHERE id = 1".to_owned();
        let info = SqlErrorInfo::from_db_error(&err, sql, 12);
        assert_eq!(info.line, Some(2));
        assert_eq!(info.column, Some(6));
        assert!(info.format_copy_text().contains("SQLSTATE 42601"));
        assert!(info.format_copy_text().contains("Ln 2, Col 6"));
    }

    #[test]
    fn metric_formatting_helpers_produce_expected_labels() {
        assert_eq!(format_duration_ms(14), "14 ms");
        assert_eq!(format_duration_ms(1420), "1.42 s");
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(4300), "4.2 KB");
        assert_eq!(format_count_with_commas(48_210), "48,210");
        assert_eq!(format_count_with_commas(999), "999");
        assert_eq!(
            DbEngine::PostgreSql.quote_qualified(Some("public"), "orders"),
            "\"public\".\"orders\""
        );
        assert_eq!(
            DbEngine::MySql.quote_qualified(Some("shop"), "orders"),
            "`shop`.`orders`"
        );
    }
}
