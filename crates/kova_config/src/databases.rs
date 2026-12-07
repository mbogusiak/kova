//! Persistent database connection profiles in `~/.config/kova/databases.toml` (`KOVA-066`).
//!
//! Uses lossless [`toml_edit::DocumentMut`] editing to preserve user comments and
//! formatting, enforces `0600` Unix permissions on save, and strictly forbids
//! storing plaintext passwords, passphrases, secrets, or tokens in TOML.

use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike, Value, value};

use crate::document::save_atomic_with_mode;
use crate::model::ConfigError;

const DEFAULT_DATABASES_TEMPLATE: &str = "\
# Kova IDE database connection profiles (Omarchy dotfiles)
# Passwords and SSH passphrases are NEVER stored here; they live in the OS keychain or memory.
";

const FORBIDDEN_SECRET_KEYS: [&str; 6] = [
    "password",
    "passphrase",
    "ssh_password",
    "ssh_passphrase",
    "secret",
    "token",
];

/// Supported database engines (SQL and `NoSQL` adapters).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DatabaseDialect {
    /// `PostgreSQL` (default port `5432`).
    #[serde(rename = "postgres")]
    Postgres,
    /// `MySQL` 8+ (default port `3306`).
    #[serde(rename = "mysql")]
    MySql,
    /// `MariaDB` 10+ (default port `3306`).
    #[serde(rename = "mariadb")]
    MariaDb,
    /// Embedded `SQLite` database file or `:memory:`.
    #[serde(rename = "sqlite")]
    Sqlite,
    /// `MongoDB` document database (default port `27017`).
    #[serde(rename = "mongodb")]
    MongoDb,
    /// `Redis` in-memory key-value store (default port `6379`).
    #[serde(rename = "redis")]
    Redis,
}

impl DatabaseDialect {
    /// Returns the default TCP port for network dialects, or `None` for file-based engines.
    #[must_use]
    pub const fn default_port(self) -> Option<u16> {
        match self {
            Self::Postgres => Some(5432),
            Self::MySql | Self::MariaDb => Some(3306),
            Self::Sqlite => None,
            Self::MongoDb => Some(27_017),
            Self::Redis => Some(6379),
        }
    }

    /// Returns `true` if this dialect reads a local file (or `:memory:`) instead of TCP.
    #[must_use]
    pub const fn is_file_based(self) -> bool {
        matches!(self, Self::Sqlite)
    }

    /// Returns `true` for relational SQL engines (`PostgreSQL`, `MySQL`, `MariaDB`, `SQLite`).
    #[must_use]
    pub const fn is_sql(self) -> bool {
        matches!(
            self,
            Self::Postgres | Self::MySql | Self::MariaDb | Self::Sqlite
        )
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
            Self::Postgres | Self::Sqlite | Self::MongoDb | Self::Redis => {
                format!("\"{}\"", ident.replace('"', "\"\""))
            }
            Self::MySql | Self::MariaDb => format!("`{}`", ident.replace('`', "``")),
        }
    }

    /// Returns a human-readable dialect label.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Postgres => "PostgreSQL",
            Self::MySql => "MySQL",
            Self::MariaDb => "MariaDB",
            Self::Sqlite => "SQLite",
            Self::MongoDb => "MongoDB",
            Self::Redis => "Redis",
        }
    }

    /// Returns the canonical lowercase identifier for the dialect.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::MySql => "mysql",
            Self::MariaDb => "mariadb",
            Self::Sqlite => "sqlite",
            Self::MongoDb => "mongodb",
            Self::Redis => "redis",
        }
    }
}

/// Environment badge classifying a connection profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentTag {
    /// No environment classification.
    #[default]
    None,
    /// Local or shared development environment.
    Dev,
    /// Pre-production / staging environment.
    Staging,
    /// Production environment (UI displays safety cues).
    Prod,
}

/// TLS/SSL verification level for network database connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SslMode {
    /// Disable TLS and use plaintext TCP.
    Disable,
    /// Attempt TLS if supported by the server, falling back to plaintext TCP.
    #[default]
    Prefer,
    /// Require TLS encryption without verifying server certificate/hostname.
    Require,
    /// Require TLS and verify the server certificate against trusted CAs.
    VerifyCa,
    /// Require TLS and verify both the CA chain and the server hostname.
    VerifyFull,
}

/// TLS/SSL configuration for a database connection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SslConfig {
    /// Requested TLS verification mode.
    pub mode: SslMode,
    /// Optional path to a custom PEM CA certificate bundle.
    pub ca_cert: Option<PathBuf>,
    /// Optional path to a PEM client certificate for mTLS.
    pub client_cert: Option<PathBuf>,
    /// Optional path to a PEM client private key for mTLS.
    pub client_key: Option<PathBuf>,
}

impl SslConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        validate_optional_path("connections.ssl.ca_cert", self.ca_cert.as_deref())?;
        validate_optional_path("connections.ssl.client_cert", self.client_cert.as_deref())?;
        validate_optional_path("connections.ssl.client_key", self.client_key.as_deref())?;
        if self.client_cert.is_some() != self.client_key.is_some() {
            return Err(ConfigError::Validation {
                field: "connections.ssl",
                reason: "client_cert and client_key must either both be set or both omitted"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

/// Authentication strategy used when opening an `OpenSSH` tunnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshAuthMethod {
    /// Authenticate with an explicit private key file (optionally passphrase-protected).
    #[default]
    KeyPair,
    /// Delegate authentication to the running `ssh-agent` (`SSH_AUTH_SOCK`).
    Agent,
    /// Authenticate with an SSH password via `SSH_ASKPASS`.
    Password,
}

/// `OpenSSH` bastion tunnel configuration for a connection profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SshTunnelConfig {
    /// Whether the SSH tunnel is active for this profile.
    pub enabled: bool,
    /// SSH bastion hostname or IP address.
    pub host: String,
    /// SSH bastion port (default `22`).
    pub port: u16,
    /// SSH login username.
    pub username: String,
    /// SSH authentication method.
    pub auth_method: SshAuthMethod,
    /// Optional path to an SSH private key (used with [`SshAuthMethod::KeyPair`]).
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

impl SshTunnelConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        validate_optional_path(
            "connections.ssh.private_key_path",
            self.private_key_path.as_deref(),
        )?;
        if !self.enabled {
            return Ok(());
        }
        if self.host.trim().is_empty() || self.host.contains('\0') {
            return Err(ConfigError::Validation {
                field: "connections.ssh.host",
                reason: "SSH host must not be empty when tunnel is enabled".to_owned(),
            });
        }
        if self.port == 0 {
            return Err(ConfigError::Validation {
                field: "connections.ssh.port",
                reason: "SSH port must be between 1 and 65535".to_owned(),
            });
        }
        if self.username.trim().is_empty() || self.username.contains('\0') {
            return Err(ConfigError::Validation {
                field: "connections.ssh.username",
                reason: "SSH username must not be empty when tunnel is enabled".to_owned(),
            });
        }
        Ok(())
    }
}

/// Where connection secrets (DB password, SSH password/passphrase) are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasswordStorage {
    /// Persist securely in the OS keychain (`Keychain` on macOS, Secret Service on Linux).
    #[default]
    Keychain,
    /// Keep only in process memory for the current IDE session.
    SessionOnly,
    /// Prompt the user on every connection attempt without storing.
    Prompt,
}

/// Connection pooling and timeout limits for a database profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PoolConfig {
    /// Maximum concurrent pooled connections (`1..=64`, default `4`).
    pub max_connections: u32,
    /// Connect timeout in seconds (`1..=300`, default `10`).
    pub connect_timeout_secs: u64,
    /// Idle connection eviction timeout in seconds (`0..=86400`, default `300`).
    pub idle_timeout_secs: u64,
    /// Default query execution timeout in seconds (`1..=86400`, default `30`).
    pub query_timeout_secs: u64,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_connections: 4,
            connect_timeout_secs: 10,
            idle_timeout_secs: 300,
            query_timeout_secs: 30,
        }
    }
}

impl PoolConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if !(1..=64).contains(&self.max_connections) {
            return Err(ConfigError::Validation {
                field: "connections.pool.max_connections",
                reason: format!("must be in 1..=64, got {}", self.max_connections),
            });
        }
        if !(1..=300).contains(&self.connect_timeout_secs) {
            return Err(ConfigError::Validation {
                field: "connections.pool.connect_timeout_secs",
                reason: format!("must be in 1..=300, got {}", self.connect_timeout_secs),
            });
        }
        if self.idle_timeout_secs > 86_400 {
            return Err(ConfigError::Validation {
                field: "connections.pool.idle_timeout_secs",
                reason: format!("must be in 0..=86400, got {}", self.idle_timeout_secs),
            });
        }
        if !(1..=86_400).contains(&self.query_timeout_secs) {
            return Err(ConfigError::Validation {
                field: "connections.pool.query_timeout_secs",
                reason: format!("must be in 1..=86400, got {}", self.query_timeout_secs),
            });
        }
        Ok(())
    }
}

/// Architectural isolation mode for database drivers (`KOVA-110`).
///
/// Only [`Self::IsolatedHelperProcess`] meets Kova's literal 0 MB pre-open and
/// post-hibernate driver RAM requirement while preserving `unsafe_code = "deny"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbDriverIsolationMode {
    /// Out-of-process driver helper spawned lazily on first Database panel open
    /// and terminated on close/hibernate so the OS reclaims 100% of driver RAM.
    #[default]
    IsolatedHelperProcess,
}

impl DbDriverIsolationMode {
    /// Returns the canonical snake-case identifier for this isolation mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IsolatedHelperProcess => "isolated_helper_process",
        }
    }
}

/// Lifecycle, timeout, and hibernation policy for isolated database driver helper
/// processes (`KOVA-110`, consumed by `KOVA-111`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DbDriverLifecyclePolicy {
    /// Selected isolation architecture.
    pub isolation_mode: DbDriverIsolationMode,
    /// Seconds of inactivity before an idle driver helper process is hibernated
    /// (`30..=86400`, default `300`).
    pub idle_hibernate_secs: u64,
    /// Graceful shutdown timeout in milliseconds before escalating from RPC shutdown
    /// to process termination (`100..=30000`, default `2000`).
    pub shutdown_grace_ms: u64,
    /// Startup and protocol handshake timeout in milliseconds (`500..=60000`, default `5000`).
    pub startup_timeout_ms: u64,
    /// Whether closing the Database panel triggers hibernation when no active
    /// transaction or pinned query console remains (`true` by default).
    pub hibernate_on_panel_close: bool,
    /// Optional soft resident-memory budget in MiB for an active helper process
    /// (`16..=4096`, default `Some(256)`).
    pub max_helper_rss_mib: Option<u32>,
}

impl Default for DbDriverLifecyclePolicy {
    fn default() -> Self {
        Self {
            isolation_mode: DbDriverIsolationMode::IsolatedHelperProcess,
            idle_hibernate_secs: 300,
            shutdown_grace_ms: 2_000,
            startup_timeout_ms: 5_000,
            hibernate_on_panel_close: true,
            max_helper_rss_mib: Some(256),
        }
    }
}

impl DbDriverLifecyclePolicy {
    /// Validates timeout and memory-budget bounds.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] if any field is outside its allowed range.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(30..=86_400).contains(&self.idle_hibernate_secs) {
            return Err(ConfigError::Validation {
                field: "db_driver_lifecycle.idle_hibernate_secs",
                reason: format!("must be in 30..=86400, got {}", self.idle_hibernate_secs),
            });
        }
        if !(100..=30_000).contains(&self.shutdown_grace_ms) {
            return Err(ConfigError::Validation {
                field: "db_driver_lifecycle.shutdown_grace_ms",
                reason: format!("must be in 100..=30000, got {}", self.shutdown_grace_ms),
            });
        }
        if !(500..=60_000).contains(&self.startup_timeout_ms) {
            return Err(ConfigError::Validation {
                field: "db_driver_lifecycle.startup_timeout_ms",
                reason: format!("must be in 500..=60000, got {}", self.startup_timeout_ms),
            });
        }
        if let Some(budget) = self.max_helper_rss_mib
            && !(16..=4_096).contains(&budget)
        {
            return Err(ConfigError::Validation {
                field: "db_driver_lifecycle.max_helper_rss_mib",
                reason: format!("must be in 16..=4096, got {budget}"),
            });
        }
        Ok(())
    }
}

/// Visibility scope of a database connection profile (`KOVA-107`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectionScope {
    /// Visible across every project.
    #[default]
    Global,
    /// Visible only when the owning project is active.
    Project {
        /// Stable `ProjectId` string identifying the owning project.
        project_id: String,
    },
}

impl ConnectionScope {
    /// Returns `true` when this profile should be shown for `active_project_id`.
    ///
    /// Global profiles are always visible; project-scoped profiles are visible only when
    /// `active_project_id` matches the profile's `project_id`.
    #[must_use]
    pub fn is_visible_for_project(&self, active_project_id: Option<&str>) -> bool {
        match self {
            Self::Global => true,
            Self::Project { project_id } => active_project_id == Some(project_id.as_str()),
        }
    }

    /// Returns the owning project identifier when this scope is [`Self::Project`].
    #[must_use]
    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::Global => None,
            Self::Project { project_id } => Some(project_id.as_str()),
        }
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if let Self::Project { project_id } = self {
            validate_project_id("connections.scope.project_id", project_id)?;
        }
        Ok(())
    }
}

/// Persistent metadata for a single database connection profile (never contains passwords).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionProfile {
    /// Stable profile identifier (slug or UUID; no `/`, `\`, `..`, or NUL).
    pub id: String,
    /// User-facing connection display name.
    pub name: String,
    /// Database engine dialect.
    pub dialect: DatabaseDialect,
    /// Visibility scope (global or bound to a specific `ProjectId`).
    #[serde(default)]
    pub scope: ConnectionScope,
    /// Optional environment classification tag.
    #[serde(default)]
    pub environment: EnvironmentTag,
    /// When `true`, enforces read-only sessions and blocks mutating statements.
    #[serde(default)]
    pub read_only: bool,
    /// Server hostname or IP address (network dialects).
    #[serde(default)]
    pub host: Option<String>,
    /// Server TCP port (defaults to [`DatabaseDialect::default_port`] when omitted).
    #[serde(default)]
    pub port: Option<u16>,
    /// Target database or schema name (network dialects).
    #[serde(default)]
    pub database: Option<String>,
    /// Login username (network dialects).
    #[serde(default)]
    pub username: Option<String>,
    /// Database file path or `":memory:"` (`SQLite` only).
    #[serde(default)]
    pub file_path: Option<PathBuf>,
    /// TLS/SSL transport configuration.
    #[serde(default)]
    pub ssl: SslConfig,
    /// Optional `OpenSSH` tunnel configuration.
    #[serde(default)]
    pub ssh: SshTunnelConfig,
    /// Secret storage preference.
    #[serde(default)]
    pub password_storage: PasswordStorage,
    /// Pool sizing and timeouts.
    #[serde(default)]
    pub pool: PoolConfig,
}

impl ConnectionProfile {
    /// Validates every field of the profile against safety and dialect constraints.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] if the `id`, `name`, network address,
    /// file path, TLS, SSH, or pool settings are invalid.
    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_profile_id(&self.id)?;
        self.scope.validate()?;
        if self.name.trim().is_empty() || self.name.contains('\0') {
            return Err(ConfigError::Validation {
                field: "connections.name",
                reason: "connection name must not be empty".to_owned(),
            });
        }

        if self.dialect.is_file_based() {
            let Some(path) = self.file_path.as_deref() else {
                return Err(ConfigError::Validation {
                    field: "connections.file_path",
                    reason: "SQLite profile requires `file_path` (path or \":memory:\")".to_owned(),
                });
            };
            validate_non_empty_path("connections.file_path", path)?;
        } else {
            let host = self.host.as_deref().map_or("", str::trim);
            if host.is_empty() || host.contains('\0') || host.chars().any(char::is_whitespace) {
                return Err(ConfigError::Validation {
                    field: "connections.host",
                    reason: format!(
                        "{} profile requires a valid non-empty host",
                        self.dialect.display_name()
                    ),
                });
            }
            if let Some(port) = self.port
                && port == 0
            {
                return Err(ConfigError::Validation {
                    field: "connections.port",
                    reason: "port must be between 1 and 65535".to_owned(),
                });
            }
            if let Some(db) = self.database.as_deref() {
                if db.trim().is_empty() || db.contains('\0') {
                    return Err(ConfigError::Validation {
                        field: "connections.database",
                        reason: "database name must not be blank when provided".to_owned(),
                    });
                }
                if self.dialect == DatabaseDialect::Redis {
                    let trimmed = db.trim();
                    let digits = trimmed
                        .strip_prefix("db")
                        .or_else(|| trimmed.strip_prefix("DB"))
                        .unwrap_or(trimmed);
                    if digits.parse::<u16>().is_err() {
                        return Err(ConfigError::Validation {
                            field: "connections.database",
                            reason: format!(
                                "Redis database index must be a non-negative integer (e.g. `0` or `db0`), got `{trimmed}`"
                            ),
                        });
                    }
                }
            }
            if let Some(user) = self.username.as_deref()
                && user.contains('\0')
            {
                return Err(ConfigError::Validation {
                    field: "connections.username",
                    reason: "username must not contain NUL bytes".to_owned(),
                });
            }
        }

        self.ssl.validate()?;
        self.ssh.validate()?;
        self.pool.validate()?;
        Ok(())
    }

    /// Returns `true` when this profile is visible for `active_project_id`.
    #[must_use]
    pub fn is_visible_for_project(&self, active_project_id: Option<&str>) -> bool {
        self.scope.is_visible_for_project(active_project_id)
    }

    /// Returns `true` when write operations must be blocked by the database engine.
    ///
    /// Both explicit `read_only = true` profiles and `EnvironmentTag::Prod` profiles
    /// enforce read-only execution at the engine layer (`KOVA-107`).
    #[must_use]
    pub const fn effective_read_only(&self) -> bool {
        self.read_only || matches!(self.environment, EnvironmentTag::Prod)
    }

    /// Returns the explicit port or the dialect's default port.
    #[must_use]
    pub fn effective_port(&self) -> Option<u16> {
        self.port.or_else(|| self.dialect.default_port())
    }

    /// Formats a password-free preview URL suitable for UI summaries and logs.
    #[must_use]
    pub fn preview_url(&self) -> String {
        if self.dialect.is_file_based() {
            let path = self
                .file_path
                .as_ref()
                .map_or_else(|| "<unset>".to_owned(), |p| p.display().to_string());
            if path == ":memory:" {
                return "sqlite::memory:".to_owned();
            }
            return format!("sqlite://{path}");
        }

        let scheme = self.dialect.as_str();
        let host = self
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .unwrap_or("localhost");

        let mut url = format!("{scheme}://");
        if let Some(user) = self
            .username
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            url.push_str(user);
            url.push('@');
        }
        url.push_str(host);
        if let Some(port) = self.effective_port() {
            url.push(':');
            url.push_str(&port.to_string());
        }
        if let Some(db) = self
            .database
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            url.push('/');
            url.push_str(db);
        }
        url
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawDatabasesFile {
    connections: Vec<ConnectionProfile>,
    project_selection: BTreeMap<String, String>,
    db_driver_lifecycle: DbDriverLifecyclePolicy,
}

/// Lossless `toml_edit::DocumentMut` wrapper for `~/.config/kova/databases.toml`.
#[derive(Debug, Clone)]
pub struct DatabasesDocument {
    doc: DocumentMut,
    profiles: Vec<ConnectionProfile>,
    project_selection: BTreeMap<String, String>,
    db_driver_lifecycle: DbDriverLifecyclePolicy,
}

impl DatabasesDocument {
    /// Parses a `databases.toml` document, rejecting any plaintext secret keys.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::ParseToml`] on syntax errors, [`ConfigError::Validation`]
    /// if forbidden secret keys, duplicate IDs, or invalid profile fields are found,
    /// or [`ConfigError::Deserialize`] on schema/type mismatches.
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        let doc = input
            .parse::<DocumentMut>()
            .map_err(|err| ConfigError::ParseToml {
                message: err.to_string(),
            })?;
        let validated = deserialize_and_validate_document(&doc)?;
        Ok(Self {
            doc,
            profiles: validated.connections,
            project_selection: validated.project_selection,
            db_driver_lifecycle: validated.db_driver_lifecycle,
        })
    }

    /// Creates an empty [`DatabasesDocument`] seeded with the default header comments.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] only if the built-in template fails to parse.
    pub fn default_template() -> Result<Self, ConfigError> {
        Self::from_toml_str(DEFAULT_DATABASES_TEMPLATE)
    }

    /// Loads `databases.toml` from `path`, or returns [`Self::default_template`]
    /// if the file does not exist yet (without creating it on disk).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Io`] on read failures, or parse/validation errors
    /// if the existing file is invalid.
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(contents) => Self::from_toml_str(&contents),
            Err(err) if err.kind() == ErrorKind::NotFound => Self::default_template(),
            Err(err) => Err(ConfigError::Io {
                path: path.to_string_lossy().into_owned(),
                message: err.to_string(),
            }),
        }
    }

    /// Returns all validated connection profiles in file order.
    #[must_use]
    pub fn profiles(&self) -> &[ConnectionProfile] {
        &self.profiles
    }

    /// Returns all profiles visible for `project_id`: global profiles plus profiles
    /// explicitly scoped to `project_id`.
    #[must_use]
    pub fn profiles_for_project(&self, project_id: Option<&str>) -> Vec<&ConnectionProfile> {
        self.profiles
            .iter()
            .filter(|profile| profile.is_visible_for_project(project_id))
            .collect()
    }

    /// Returns the remembered data source ID for `project_id` if it exists and is
    /// visible for `project_id`. Unknown or foreign-project IDs yield `None`.
    #[must_use]
    pub fn selected_profile_for_project(&self, project_id: &str) -> Option<&str> {
        let selected_id = self.project_selection.get(project_id)?;
        let profile = self.profile(selected_id)?;
        profile
            .is_visible_for_project(Some(project_id))
            .then_some(selected_id.as_str())
    }

    /// Persists or clears the remembered data source selection for `project_id` in
    /// `[project_selection]` without mutating any [`ConnectionProfile`] or secrets.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] if `project_id` is invalid or `profile_id`
    /// does not refer to a profile visible for `project_id`.
    pub fn set_selected_profile_for_project(
        &mut self,
        project_id: &str,
        profile_id: Option<&str>,
    ) -> Result<(), ConfigError> {
        validate_project_id("project_selection", project_id)?;
        if let Some(pid) = profile_id {
            let Some(profile) = self.profile(pid) else {
                return Err(ConfigError::Validation {
                    field: "project_selection",
                    reason: format!("unknown connection profile id `{pid}`"),
                });
            };
            if !profile.is_visible_for_project(Some(project_id)) {
                return Err(ConfigError::Validation {
                    field: "project_selection",
                    reason: format!(
                        "connection profile `{pid}` is not visible for project `{project_id}`"
                    ),
                });
            }
        }

        let prev_doc = self.doc.clone();
        let prev_profiles = self.profiles.clone();
        let prev_selection = self.project_selection.clone();

        if let Err(err) = apply_project_selection_to_doc(&mut self.doc, project_id, profile_id) {
            self.doc = prev_doc;
            self.profiles = prev_profiles;
            self.project_selection = prev_selection;
            return Err(err);
        }

        match deserialize_and_validate_document(&self.doc) {
            Ok(validated) => {
                self.profiles = validated.connections;
                self.project_selection = validated.project_selection;
                self.db_driver_lifecycle = validated.db_driver_lifecycle;
                Ok(())
            }
            Err(err) => {
                self.doc = prev_doc;
                self.profiles = prev_profiles;
                self.project_selection = prev_selection;
                Err(err)
            }
        }
    }

    /// Looks up a connection profile by `id`.
    #[must_use]
    pub fn profile(&self, id: &str) -> Option<&ConnectionProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    /// Returns the configured isolated DB driver lifecycle policy (`KOVA-110` / `KOVA-111`).
    #[must_use]
    pub const fn driver_lifecycle_policy(&self) -> &DbDriverLifecyclePolicy {
        &self.db_driver_lifecycle
    }

    /// Updates `[db_driver_lifecycle]` in `databases.toml`, preserving surrounding comments
    /// and formatting.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] if `policy` violates range bounds, or
    /// [`ConfigError::InvalidPath`] if `db_driver_lifecycle` is not a TOML table.
    pub fn set_driver_lifecycle_policy(
        &mut self,
        policy: &DbDriverLifecyclePolicy,
    ) -> Result<(), ConfigError> {
        policy.validate()?;
        let prev_doc = self.doc.clone();
        let prev_profiles = self.profiles.clone();
        let prev_selection = self.project_selection.clone();
        let prev_lifecycle = self.db_driver_lifecycle.clone();

        if let Err(err) = apply_driver_lifecycle_to_doc(&mut self.doc, policy) {
            self.doc = prev_doc;
            self.profiles = prev_profiles;
            self.project_selection = prev_selection;
            self.db_driver_lifecycle = prev_lifecycle;
            return Err(err);
        }

        match deserialize_and_validate_document(&self.doc) {
            Ok(validated) => {
                self.profiles = validated.connections;
                self.project_selection = validated.project_selection;
                self.db_driver_lifecycle = validated.db_driver_lifecycle;
                Ok(())
            }
            Err(err) => {
                self.doc = prev_doc;
                self.profiles = prev_profiles;
                self.project_selection = prev_selection;
                self.db_driver_lifecycle = prev_lifecycle;
                Err(err)
            }
        }
    }

    /// Inserts a new connection profile or updates an existing profile with the
    /// same `id`, preserving surrounding comments and formatting.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] if `profile` fails validation, or
    /// [`ConfigError::Deserialize`] / [`ConfigError::InvalidPath`] if the TOML
    /// structure cannot be updated.
    pub fn upsert_profile(&mut self, profile: &ConnectionProfile) -> Result<(), ConfigError> {
        profile.validate()?;
        let prev_doc = self.doc.clone();
        let prev_profiles = self.profiles.clone();
        let prev_selection = self.project_selection.clone();

        if let Err(err) = apply_upsert_to_doc(&mut self.doc, profile) {
            self.doc = prev_doc;
            self.profiles = prev_profiles;
            self.project_selection = prev_selection;
            return Err(err);
        }

        match deserialize_and_validate_document(&self.doc) {
            Ok(validated) => {
                self.profiles = validated.connections;
                self.project_selection = validated.project_selection;
                self.db_driver_lifecycle = validated.db_driver_lifecycle;
                Ok(())
            }
            Err(err) => {
                self.doc = prev_doc;
                self.profiles = prev_profiles;
                self.project_selection = prev_selection;
                Err(err)
            }
        }
    }

    /// Removes the profile matching `id` from `[[connections]]`. Returns `true`
    /// if an entry was removed.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if the underlying TOML document becomes invalid.
    pub fn remove_profile(&mut self, id: &str) -> Result<bool, ConfigError> {
        let Some(Item::ArrayOfTables(aot)) = self.doc.get_mut("connections") else {
            return Ok(false);
        };
        let Some(idx) = aot
            .iter()
            .position(|tbl| tbl.get("id").and_then(Item::as_str) == Some(id))
        else {
            return Ok(false);
        };

        let prev_doc = self.doc.clone();
        let prev_profiles = self.profiles.clone();
        let prev_selection = self.project_selection.clone();

        if let Some(Item::ArrayOfTables(aot_mut)) = self.doc.get_mut("connections") {
            aot_mut.remove(idx);
        }

        match deserialize_and_validate_document(&self.doc) {
            Ok(validated) => {
                self.profiles = validated.connections;
                self.project_selection = validated.project_selection;
                self.db_driver_lifecycle = validated.db_driver_lifecycle;
                Ok(true)
            }
            Err(err) => {
                self.doc = prev_doc;
                self.profiles = prev_profiles;
                self.project_selection = prev_selection;
                Err(err)
            }
        }
    }

    /// Atomically writes `databases.toml` to `path` with `0600` permissions on Unix.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Io`] if writing, setting permissions, syncing, or
    /// renaming fails.
    pub fn save_to_file(&self, path: &Path) -> Result<(), ConfigError> {
        save_atomic_with_mode(path, &self.to_toml_string(), Some(0o600))
    }

    /// Renders the CST document back to TOML while preserving untouched comments.
    #[must_use]
    pub fn to_toml_string(&self) -> String {
        self.doc.to_string()
    }
}

fn validate_profile_id(id: &str) -> Result<(), ConfigError> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains(['/', '\\', '\0'])
        || id.contains("..")
        || id.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(ConfigError::Validation {
            field: "connections.id",
            reason: format!(
                "invalid profile id `{id}` (must be non-empty without path separators, `..`, whitespace, or NUL)"
            ),
        });
    }
    Ok(())
}

fn validate_project_id(field: &'static str, id: &str) -> Result<(), ConfigError> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains(['/', '\\', '\0'])
        || id.contains("..")
        || id.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(ConfigError::Validation {
            field,
            reason: format!(
                "invalid project id `{id}` (must be non-empty without path separators, `..`, whitespace, or NUL)"
            ),
        });
    }
    Ok(())
}

fn validate_optional_path(field: &'static str, path: Option<&Path>) -> Result<(), ConfigError> {
    if let Some(p) = path {
        validate_non_empty_path(field, p)?;
    }
    Ok(())
}

fn validate_non_empty_path(field: &'static str, path: &Path) -> Result<(), ConfigError> {
    let raw = path.as_os_str();
    if raw.is_empty()
        || path.to_string_lossy().trim().is_empty()
        || raw.as_encoded_bytes().contains(&0)
    {
        return Err(ConfigError::Validation {
            field,
            reason: "path must not be empty or contain NUL bytes".to_owned(),
        });
    }
    Ok(())
}

fn deserialize_and_validate_document(doc: &DocumentMut) -> Result<RawDatabasesFile, ConfigError> {
    reject_forbidden_secret_keys_in_table(doc.as_table())?;

    let raw: RawDatabasesFile =
        toml_edit::de::from_document(doc.clone()).map_err(|err| ConfigError::Deserialize {
            message: err.to_string(),
        })?;

    raw.db_driver_lifecycle.validate()?;

    let mut seen_ids = HashSet::with_capacity(raw.connections.len());
    for profile in &raw.connections {
        profile.validate()?;
        if !seen_ids.insert(profile.id.clone()) {
            return Err(ConfigError::Validation {
                field: "connections.id",
                reason: format!("duplicate connection profile id `{}`", profile.id),
            });
        }
    }

    for (project_id, selected_id) in &raw.project_selection {
        validate_project_id("project_selection", project_id)?;
        validate_profile_id(selected_id)?;
    }

    Ok(raw)
}

fn apply_driver_lifecycle_to_doc(
    doc: &mut DocumentMut,
    policy: &DbDriverLifecyclePolicy,
) -> Result<(), ConfigError> {
    match doc.get_mut("db_driver_lifecycle") {
        Some(Item::Table(tbl)) => {
            write_driver_lifecycle_policy(tbl, policy);
            Ok(())
        }
        Some(_) => Err(ConfigError::InvalidPath {
            path: "db_driver_lifecycle".to_owned(),
            reason: "`db_driver_lifecycle` must be a TOML table (`[db_driver_lifecycle]`)"
                .to_owned(),
        }),
        None => {
            let mut tbl = Table::new();
            tbl.set_implicit(false);
            write_driver_lifecycle_policy(&mut tbl, policy);
            doc.insert("db_driver_lifecycle", Item::Table(tbl));
            Ok(())
        }
    }
}

fn write_driver_lifecycle_policy(tbl: &mut Table, policy: &DbDriverLifecyclePolicy) {
    set_str(tbl, "isolation_mode", Some(policy.isolation_mode.as_str()));
    set_i64(
        tbl,
        "idle_hibernate_secs",
        Some(i64::try_from(policy.idle_hibernate_secs).unwrap_or(i64::MAX)),
    );
    set_i64(
        tbl,
        "shutdown_grace_ms",
        Some(i64::try_from(policy.shutdown_grace_ms).unwrap_or(i64::MAX)),
    );
    set_i64(
        tbl,
        "startup_timeout_ms",
        Some(i64::try_from(policy.startup_timeout_ms).unwrap_or(i64::MAX)),
    );
    set_bool(
        tbl,
        "hibernate_on_panel_close",
        policy.hibernate_on_panel_close,
    );
    set_i64(
        tbl,
        "max_helper_rss_mib",
        policy.max_helper_rss_mib.map(i64::from),
    );
}

fn apply_project_selection_to_doc(
    doc: &mut DocumentMut,
    project_id: &str,
    profile_id: Option<&str>,
) -> Result<(), ConfigError> {
    match doc.get_mut("project_selection") {
        Some(Item::Table(tbl)) => {
            set_str(tbl, project_id, profile_id);
            Ok(())
        }
        Some(_) => Err(ConfigError::InvalidPath {
            path: "project_selection".to_owned(),
            reason: "`project_selection` must be a TOML table (`[project_selection]`)".to_owned(),
        }),
        None => {
            if let Some(pid) = profile_id {
                let mut tbl = Table::new();
                tbl.set_implicit(false);
                set_str(&mut tbl, project_id, Some(pid));
                doc.insert("project_selection", Item::Table(tbl));
            }
            Ok(())
        }
    }
}

fn reject_forbidden_secret_keys_in_table(table: &dyn TableLike) -> Result<(), ConfigError> {
    for (key, item) in table.iter() {
        let lower = key.to_ascii_lowercase();
        if FORBIDDEN_SECRET_KEYS.contains(&lower.as_str()) {
            return Err(ConfigError::Validation {
                field: "connections",
                reason: format!(
                    "plaintext secret key `{key}` is forbidden in databases.toml; store secrets in OS keychain"
                ),
            });
        }
        reject_forbidden_secret_keys_in_item(item)?;
    }
    Ok(())
}

fn reject_forbidden_secret_keys_in_item(item: &Item) -> Result<(), ConfigError> {
    match item {
        Item::Table(sub) => reject_forbidden_secret_keys_in_table(sub),
        Item::ArrayOfTables(aot) => {
            for tbl in aot {
                reject_forbidden_secret_keys_in_table(tbl)?;
            }
            Ok(())
        }
        Item::Value(val) => reject_forbidden_secret_keys_in_value(val),
        Item::None => Ok(()),
    }
}

fn reject_forbidden_secret_keys_in_value(val: &Value) -> Result<(), ConfigError> {
    match val {
        Value::InlineTable(inline) => reject_forbidden_secret_keys_in_table(inline),
        Value::Array(arr) => {
            for elem in arr {
                reject_forbidden_secret_keys_in_value(elem)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn apply_upsert_to_doc(
    doc: &mut DocumentMut,
    profile: &ConnectionProfile,
) -> Result<(), ConfigError> {
    match doc.get_mut("connections") {
        Some(Item::ArrayOfTables(aot)) => {
            if let Some(existing) = aot
                .iter_mut()
                .find(|tbl| tbl.get("id").and_then(Item::as_str) == Some(profile.id.as_str()))
            {
                write_connection_profile(existing, profile);
            } else {
                let mut table = Table::new();
                write_connection_profile(&mut table, profile);
                aot.push(table);
            }
            Ok(())
        }
        Some(_) => Err(ConfigError::InvalidPath {
            path: "connections".to_owned(),
            reason: "`connections` must be an array of tables (`[[connections]]`)".to_owned(),
        }),
        None => {
            let mut aot = ArrayOfTables::new();
            let mut table = Table::new();
            write_connection_profile(&mut table, profile);
            aot.push(table);
            doc.insert("connections", Item::ArrayOfTables(aot));
            Ok(())
        }
    }
}

fn write_connection_profile(table: &mut Table, profile: &ConnectionProfile) {
    set_str(table, "id", Some(&profile.id));
    set_str(table, "name", Some(&profile.name));
    set_str(table, "dialect", Some(profile.dialect.as_str()));

    if profile.environment != EnvironmentTag::default() || table.contains_key("environment") {
        set_str(
            table,
            "environment",
            Some(environment_as_str(profile.environment)),
        );
    }
    if profile.read_only || table.contains_key("read_only") {
        set_bool(table, "read_only", profile.read_only);
    }

    set_str(table, "host", profile.host.as_deref());
    set_i64(table, "port", profile.port.map(i64::from));
    set_str(table, "database", profile.database.as_deref());
    set_str(table, "username", profile.username.as_deref());
    let file_path_str = profile
        .file_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    set_str(table, "file_path", file_path_str.as_deref());

    if profile.password_storage != PasswordStorage::default()
        || table.contains_key("password_storage")
    {
        set_str(
            table,
            "password_storage",
            Some(password_storage_as_str(profile.password_storage)),
        );
    }

    write_scope_subtable(table, &profile.scope);
    write_ssl_subtable(table, &profile.ssl);
    write_ssh_subtable(table, &profile.ssh);
    write_pool_subtable(table, &profile.pool);
}

fn write_scope_subtable(parent: &mut Table, scope: &ConnectionScope) {
    match scope {
        ConnectionScope::Global => {
            if parent.contains_key("scope") {
                let sub = ensure_subtable(parent, "scope");
                set_str(sub, "kind", Some("global"));
                drop(sub.remove("project_id"));
            }
        }
        ConnectionScope::Project { project_id } => {
            let sub = ensure_subtable(parent, "scope");
            set_str(sub, "kind", Some("project"));
            set_str(sub, "project_id", Some(project_id));
        }
    }
}

fn write_ssl_subtable(parent: &mut Table, ssl: &SslConfig) {
    if *ssl == SslConfig::default() && !parent.contains_key("ssl") {
        return;
    }
    let sub = ensure_subtable(parent, "ssl");
    set_str(sub, "mode", Some(ssl_mode_as_str(ssl.mode)));
    let ca = ssl
        .ca_cert
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let cert = ssl
        .client_cert
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let key = ssl
        .client_key
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    set_str(sub, "ca_cert", ca.as_deref());
    set_str(sub, "client_cert", cert.as_deref());
    set_str(sub, "client_key", key.as_deref());
}

fn write_ssh_subtable(parent: &mut Table, ssh: &SshTunnelConfig) {
    if !ssh.enabled && *ssh == SshTunnelConfig::default() && !parent.contains_key("ssh") {
        return;
    }
    let sub = ensure_subtable(parent, "ssh");
    set_bool(sub, "enabled", ssh.enabled);
    if ssh.enabled || !ssh.host.is_empty() || sub.contains_key("host") {
        set_str(sub, "host", Some(&ssh.host));
    }
    if ssh.enabled || ssh.port != 22 || sub.contains_key("port") {
        set_i64(sub, "port", Some(i64::from(ssh.port)));
    }
    if ssh.enabled || !ssh.username.is_empty() || sub.contains_key("username") {
        set_str(sub, "username", Some(&ssh.username));
    }
    if ssh.enabled || ssh.auth_method != SshAuthMethod::default() || sub.contains_key("auth_method")
    {
        set_str(sub, "auth_method", Some(ssh_auth_as_str(ssh.auth_method)));
    }
    let pk = ssh
        .private_key_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    set_str(sub, "private_key_path", pk.as_deref());
}

fn write_pool_subtable(parent: &mut Table, pool: &PoolConfig) {
    if *pool == PoolConfig::default() && !parent.contains_key("pool") {
        return;
    }
    let sub = ensure_subtable(parent, "pool");
    set_i64(
        sub,
        "max_connections",
        Some(i64::from(pool.max_connections)),
    );
    set_i64(
        sub,
        "connect_timeout_secs",
        i64::try_from(pool.connect_timeout_secs).ok(),
    );
    set_i64(
        sub,
        "idle_timeout_secs",
        i64::try_from(pool.idle_timeout_secs).ok(),
    );
    set_i64(
        sub,
        "query_timeout_secs",
        i64::try_from(pool.query_timeout_secs).ok(),
    );
}

fn ensure_subtable<'a>(parent: &'a mut Table, key: &str) -> &'a mut Table {
    if !parent.get(key).is_some_and(Item::is_table) {
        let mut tbl = Table::new();
        tbl.set_implicit(false);
        parent.insert(key, Item::Table(tbl));
    }
    // Safety: inserted a Table above if missing or non-table.
    parent
        .get_mut(key)
        .and_then(Item::as_table_mut)
        .unwrap_or_else(|| unreachable_table_fallback())
}

fn unreachable_table_fallback() -> &'static mut Table {
    unreachable!("subtable was just inserted as Item::Table")
}

fn set_str(table: &mut Table, key: &str, new: Option<&str>) {
    match new {
        Some(s) if table.get(key).and_then(Item::as_str) == Some(s) => {}
        Some(s) => insert_preserving_decor(table, key, Value::from(s)),
        None => drop(table.remove(key)),
    }
}

fn set_bool(table: &mut Table, key: &str, new: bool) {
    if table.get(key).and_then(Item::as_bool) == Some(new) {
        return;
    }
    insert_preserving_decor(table, key, Value::from(new));
}

fn set_i64(table: &mut Table, key: &str, new: Option<i64>) {
    match new {
        Some(n) if table.get(key).and_then(Item::as_integer) == Some(n) => {}
        Some(n) => insert_preserving_decor(table, key, Value::from(n)),
        None => drop(table.remove(key)),
    }
}

fn insert_preserving_decor(table: &mut Table, key: &str, mut val: Value) {
    if let Some(Item::Value(existing_val)) = table.get_mut(key) {
        *val.decor_mut() = existing_val.decor().clone();
        *existing_val = val;
    } else {
        table.insert(key, value(val));
    }
}

const fn environment_as_str(tag: EnvironmentTag) -> &'static str {
    match tag {
        EnvironmentTag::None => "none",
        EnvironmentTag::Dev => "dev",
        EnvironmentTag::Staging => "staging",
        EnvironmentTag::Prod => "prod",
    }
}

const fn password_storage_as_str(storage: PasswordStorage) -> &'static str {
    match storage {
        PasswordStorage::Keychain => "keychain",
        PasswordStorage::SessionOnly => "session_only",
        PasswordStorage::Prompt => "prompt",
    }
}

const fn ssl_mode_as_str(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "disable",
        SslMode::Prefer => "prefer",
        SslMode::Require => "require",
        SslMode::VerifyCa => "verify_ca",
        SslMode::VerifyFull => "verify_full",
    }
}

const fn ssh_auth_as_str(auth: SshAuthMethod) -> &'static str {
    match auth {
        SshAuthMethod::KeyPair => "key_pair",
        SshAuthMethod::Agent => "agent",
        SshAuthMethod::Password => "password",
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::{
        ConnectionProfile, ConnectionScope, DatabaseDialect, DatabasesDocument,
        DbDriverIsolationMode, DbDriverLifecyclePolicy, EnvironmentTag, PasswordStorage,
        PoolConfig, SshAuthMethod, SshTunnelConfig, SslConfig, SslMode,
    };
    use crate::model::ConfigError;

    fn sample_pg_profile(id: &str) -> ConnectionProfile {
        ConnectionProfile {
            id: id.to_owned(),
            name: "Local Postgres".to_owned(),
            dialect: DatabaseDialect::Postgres,
            scope: ConnectionScope::Global,
            environment: EnvironmentTag::Dev,
            read_only: false,
            host: Some("db.internal".to_owned()),
            port: Some(5432),
            database: Some("app_dev".to_owned()),
            username: Some("kova".to_owned()),
            file_path: None,
            ssl: SslConfig {
                mode: SslMode::VerifyFull,
                ca_cert: None,
                client_cert: None,
                client_key: None,
            },
            ssh: SshTunnelConfig::default(),
            password_storage: PasswordStorage::Keychain,
            pool: PoolConfig::default(),
        }
    }

    #[test]
    fn dialect_helpers_match_spec() {
        assert_eq!(DatabaseDialect::Postgres.default_port(), Some(5432));
        assert_eq!(DatabaseDialect::MySql.default_port(), Some(3306));
        assert_eq!(DatabaseDialect::MariaDb.default_port(), Some(3306));
        assert_eq!(DatabaseDialect::Sqlite.default_port(), None);
        assert_eq!(DatabaseDialect::MongoDb.default_port(), Some(27_017));
        assert_eq!(DatabaseDialect::Redis.default_port(), Some(6379));

        assert!(!DatabaseDialect::Postgres.is_file_based());
        assert!(DatabaseDialect::Sqlite.is_file_based());
        assert!(DatabaseDialect::Postgres.is_sql());
        assert!(DatabaseDialect::MongoDb.is_nosql());
        assert!(DatabaseDialect::Redis.is_nosql());
        assert!(!DatabaseDialect::MongoDb.is_sql());
        assert!(!DatabaseDialect::Redis.is_sql());

        assert_eq!(DatabaseDialect::MongoDb.display_name(), "MongoDB");
        assert_eq!(DatabaseDialect::MongoDb.as_str(), "mongodb");
        assert_eq!(DatabaseDialect::Redis.display_name(), "Redis");
        assert_eq!(DatabaseDialect::Redis.as_str(), "redis");

        assert_eq!(
            DatabaseDialect::Postgres.quote_ident("my\"col"),
            "\"my\"\"col\""
        );
        assert_eq!(DatabaseDialect::MySql.quote_ident("my`col"), "`my``col`");
        assert_eq!(DatabaseDialect::MariaDb.quote_ident("users"), "`users`");
        assert_eq!(DatabaseDialect::Sqlite.quote_ident("users"), "\"users\"");
    }

    #[test]
    fn mongodb_and_redis_profiles_validate_and_enforce_prod_read_only() {
        let mut mongo = sample_pg_profile("mongo-prod");
        mongo.name = "Orders Mongo".to_owned();
        mongo.dialect = DatabaseDialect::MongoDb;
        mongo.environment = EnvironmentTag::Prod;
        mongo.read_only = false;
        mongo.port = None;
        mongo.database = Some("orders".to_owned());
        mongo.validate().expect("valid mongo profile");
        assert_eq!(mongo.effective_port(), Some(27_017));
        assert!(mongo.effective_read_only());
        assert_eq!(
            mongo.preview_url(),
            "mongodb://kova@db.internal:27017/orders"
        );

        let mut redis = sample_pg_profile("redis-prod");
        redis.name = "Cache Redis".to_owned();
        redis.dialect = DatabaseDialect::Redis;
        redis.environment = EnvironmentTag::Prod;
        redis.read_only = false;
        redis.port = None;
        redis.database = Some("0".to_owned());
        redis.validate().expect("valid redis profile");
        assert_eq!(redis.effective_port(), Some(6379));
        assert!(redis.effective_read_only());
        assert_eq!(redis.preview_url(), "redis://kova@db.internal:6379/0");

        let mut redis_db_prefix = redis.clone();
        redis_db_prefix.database = Some("db3".to_owned());
        redis_db_prefix.validate().expect("db3 valid");

        let mut redis_bad_db = redis;
        redis_bad_db.database = Some("not-a-db".to_owned());
        assert!(redis_bad_db.validate().is_err());

        let mut doc = DatabasesDocument::default_template().expect("template");
        doc.upsert_profile(&mongo).expect("upsert mongo");
        doc.upsert_profile(&redis_db_prefix).expect("upsert redis");
        let serialized = doc.to_toml_string();
        assert!(serialized.contains("dialect = \"mongodb\""));
        assert!(serialized.contains("dialect = \"redis\""));
        let reparsed = DatabasesDocument::from_toml_str(&serialized).expect("reparse");
        assert_eq!(reparsed.profiles().len(), 2);
    }

    #[test]
    fn lossless_round_trip_preserves_comments_and_inline_decor() {
        let initial = r#"# Team shared header comment
[[connections]]
# Primary dev database
id = "pg-dev"
name = "Old Name" # inline comment
dialect = "postgres"
environment = "dev"
host = "localhost"
port = 5432
database = "kova"
username = "dev"

[connections.ssl]
mode = "prefer" # keep inline
"#;

        let mut doc = DatabasesDocument::from_toml_str(initial).expect("valid initial TOML");
        assert_eq!(doc.profiles().len(), 1);
        assert_eq!(doc.profiles()[0].name, "Old Name");

        let mut updated = doc.profiles()[0].clone();
        updated.name = "Renamed Dev PG".to_owned();
        updated.read_only = true;
        doc.upsert_profile(&updated).expect("upsert should succeed");

        let rendered = doc.to_toml_string();
        assert!(rendered.contains("# Team shared header comment"));
        assert!(rendered.contains("# Primary dev database"));
        assert!(rendered.contains("\"Renamed Dev PG\" # inline comment"));
        assert!(rendered.contains("mode = \"prefer\" # keep inline"));

        let reparsed = DatabasesDocument::from_toml_str(&rendered).expect("reparse should succeed");
        assert_eq!(reparsed.profiles()[0].name, "Renamed Dev PG");
        assert!(reparsed.profiles()[0].read_only);
    }

    #[test]
    fn rejects_plaintext_passwords_in_entry_and_subtables() {
        let bad_cases = [
            r#"
[[connections]]
id = "pg-1"
name = "Bad"
dialect = "postgres"
host = "localhost"
password = "secret"
"#,
            r#"
[[connections]]
id = "pg-2"
name = "Bad SSH"
dialect = "postgres"
host = "localhost"

[connections.ssh]
enabled = true
host = "bastion"
username = "ops"
ssh_passphrase = "nope"
"#,
            r#"
[[connections]]
id = "pg-3"
name = "Bad Inline SSL"
dialect = "postgres"
host = "localhost"
ssl = { mode = "require", token = "leak" }
"#,
        ];

        for toml_str in bad_cases {
            let err = DatabasesDocument::from_toml_str(toml_str)
                .expect_err("plaintext secret key must be rejected");
            assert!(
                matches!(err, ConfigError::Validation { .. }),
                "expected ConfigError::Validation, got {err:?}"
            );
        }
    }

    #[test]
    fn validates_profile_constraints_and_preview_url() {
        let mut pg = sample_pg_profile("prod-pg");
        assert_eq!(pg.preview_url(), "postgres://kova@db.internal:5432/app_dev");

        pg.id = "../escape".to_owned();
        assert!(matches!(
            pg.validate(),
            Err(ConfigError::Validation {
                field: "connections.id",
                ..
            })
        ));

        pg = sample_pg_profile("prod-pg");
        pg.port = Some(0);
        assert!(matches!(
            pg.validate(),
            Err(ConfigError::Validation {
                field: "connections.port",
                ..
            })
        ));

        pg = sample_pg_profile("prod-pg");
        pg.ssl.client_cert = Some(PathBuf::from("/tmp/client.crt"));
        assert!(matches!(
            pg.validate(),
            Err(ConfigError::Validation {
                field: "connections.ssl",
                ..
            })
        ));

        pg = sample_pg_profile("prod-pg");
        pg.ssh = SshTunnelConfig {
            enabled: true,
            host: String::new(),
            port: 22,
            username: "bastion".to_owned(),
            auth_method: SshAuthMethod::Agent,
            private_key_path: None,
        };
        assert!(matches!(
            pg.validate(),
            Err(ConfigError::Validation {
                field: "connections.ssh.host",
                ..
            })
        ));

        let sqlite = ConnectionProfile {
            id: "local-sqlite".to_owned(),
            name: "In Memory".to_owned(),
            dialect: DatabaseDialect::Sqlite,
            scope: ConnectionScope::Global,
            environment: EnvironmentTag::None,
            read_only: false,
            host: None,
            port: None,
            database: None,
            username: None,
            file_path: Some(PathBuf::from(":memory:")),
            ssl: SslConfig::default(),
            ssh: SshTunnelConfig::default(),
            password_storage: PasswordStorage::Prompt,
            pool: PoolConfig::default(),
        };
        sqlite.validate().expect("valid sqlite profile");
        assert_eq!(sqlite.preview_url(), "sqlite::memory:");
    }

    #[test]
    fn upsert_remove_and_save_atomic_with_0600_permissions() {
        let dir = TempDir::new().expect("tempdir");
        let file = dir.path().join("databases.toml");

        let mut doc = DatabasesDocument::load_or_default(&file).expect("default template");
        assert_eq!(doc.profiles(), []);

        doc.upsert_profile(&sample_pg_profile("pg-1"))
            .expect("insert pg-1");
        doc.upsert_profile(&sample_pg_profile("pg-2"))
            .expect("insert pg-2");
        assert_eq!(doc.profiles().len(), 2);

        assert!(doc.remove_profile("pg-1").expect("remove pg-1"));
        assert!(!doc.remove_profile("missing").expect("remove missing"));
        assert_eq!(doc.profiles().len(), 1);
        assert_eq!(doc.profiles()[0].id, "pg-2");

        doc.save_to_file(&file).expect("save atomic");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = DatabasesDocument::load_or_default(&file).expect("reload");
        assert_eq!(reloaded.profiles().len(), 1);
        assert_eq!(reloaded.profiles()[0].id, "pg-2");
    }

    #[test]
    fn legacy_toml_defaults_to_global_scope_and_filters_by_project() {
        let legacy = r#"
[[connections]]
id = "global-pg"
name = "Global PG"
dialect = "postgres"
host = "localhost"
port = 5432
database = "global"
username = "dev"
"#;
        let mut doc = DatabasesDocument::from_toml_str(legacy).expect("parse legacy toml");
        assert_eq!(doc.profiles().len(), 1);
        assert_eq!(doc.profiles()[0].scope, ConnectionScope::Global);

        let mut proj_a = sample_pg_profile("proj-a-db");
        proj_a.scope = ConnectionScope::Project {
            project_id: "proj-alpha".to_owned(),
        };
        let mut proj_b = sample_pg_profile("proj-b-db");
        proj_b.scope = ConnectionScope::Project {
            project_id: "proj-beta".to_owned(),
        };
        doc.upsert_profile(&proj_a).expect("upsert proj-a");
        doc.upsert_profile(&proj_b).expect("upsert proj-b");

        let alpha_ids: Vec<&str> = doc
            .profiles_for_project(Some("proj-alpha"))
            .into_iter()
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(alpha_ids, vec!["global-pg", "proj-a-db"]);

        let beta_ids: Vec<&str> = doc
            .profiles_for_project(Some("proj-beta"))
            .into_iter()
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(beta_ids, vec!["global-pg", "proj-b-db"]);

        let none_ids: Vec<&str> = doc
            .profiles_for_project(None)
            .into_iter()
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(none_ids, vec!["global-pg"]);
    }

    #[test]
    fn project_selection_persists_without_mutating_profiles_and_handles_unknown_safely() {
        let dir = TempDir::new().expect("tempdir");
        let file = dir.path().join("databases.toml");

        let mut doc = DatabasesDocument::default_template().expect("template");
        let global = sample_pg_profile("global-db");
        let mut scoped = sample_pg_profile("alpha-db");
        scoped.scope = ConnectionScope::Project {
            project_id: "proj-alpha".to_owned(),
        };
        doc.upsert_profile(&global).expect("upsert global");
        doc.upsert_profile(&scoped).expect("upsert scoped");
        let profiles_before = doc.profiles().to_vec();

        doc.set_selected_profile_for_project("proj-alpha", Some("alpha-db"))
            .expect("select alpha-db for proj-alpha");
        doc.set_selected_profile_for_project("proj-beta", Some("global-db"))
            .expect("select global-db for proj-beta");

        // Selecting a foreign-project profile must be rejected.
        assert!(matches!(
            doc.set_selected_profile_for_project("proj-beta", Some("alpha-db")),
            Err(ConfigError::Validation {
                field: "project_selection",
                ..
            })
        ));
        // Selection never modifies ConnectionProfile entries.
        assert_eq!(doc.profiles(), profiles_before.as_slice());

        doc.save_to_file(&file).expect("save");
        let reloaded = DatabasesDocument::load_or_default(&file).expect("reload");
        assert_eq!(
            reloaded.selected_profile_for_project("proj-alpha"),
            Some("alpha-db")
        );
        assert_eq!(
            reloaded.selected_profile_for_project("proj-beta"),
            Some("global-db")
        );
        assert_eq!(reloaded.selected_profile_for_project("proj-gamma"), None);

        // Unknown profile ID in [project_selection] resolves safely to None.
        let with_stale = format!(
            "{}\n[project_selection]\nproj-orphan = \"deleted-profile\"\n",
            reloaded
                .to_toml_string()
                .split("[project_selection]")
                .next()
                .unwrap_or("")
        );
        let parsed = DatabasesDocument::from_toml_str(&with_stale).expect("parse stale selection");
        assert_eq!(parsed.selected_profile_for_project("proj-orphan"), None);
    }

    #[test]
    fn scope_rejects_invalid_project_ids_and_prod_is_effectively_read_only() {
        for bad in ["", ".", "..", "a/b", "a\\b", "has space", "bad\0id"] {
            let mut profile = sample_pg_profile("bad-scope");
            profile.scope = ConnectionScope::Project {
                project_id: bad.to_owned(),
            };
            assert!(
                matches!(
                    profile.validate(),
                    Err(ConfigError::Validation {
                        field: "connections.scope.project_id",
                        ..
                    })
                ),
                "expected rejection for project_id `{bad:?}`"
            );
        }

        let mut prod = sample_pg_profile("prod-pg");
        prod.environment = EnvironmentTag::Prod;
        prod.read_only = false;
        assert!(prod.effective_read_only());

        let mut dev_rw = sample_pg_profile("dev-pg");
        dev_rw.environment = EnvironmentTag::Dev;
        dev_rw.read_only = false;
        assert!(!dev_rw.effective_read_only());

        dev_rw.read_only = true;
        assert!(dev_rw.effective_read_only());
    }

    #[test]
    fn driver_lifecycle_policy_defaults_and_validation() {
        let policy = DbDriverLifecyclePolicy::default();
        assert_eq!(
            policy.isolation_mode,
            DbDriverIsolationMode::IsolatedHelperProcess
        );
        assert_eq!(policy.isolation_mode.as_str(), "isolated_helper_process");
        assert!(policy.hibernate_on_panel_close);
        assert_eq!(policy.max_helper_rss_mib, Some(256));
        assert!(policy.validate().is_ok());

        let mut bad_idle = policy.clone();
        bad_idle.idle_hibernate_secs = 10;
        assert!(matches!(
            bad_idle.validate(),
            Err(ConfigError::Validation {
                field: "db_driver_lifecycle.idle_hibernate_secs",
                ..
            })
        ));

        let mut bad_grace = policy.clone();
        bad_grace.shutdown_grace_ms = 50;
        assert!(matches!(
            bad_grace.validate(),
            Err(ConfigError::Validation {
                field: "db_driver_lifecycle.shutdown_grace_ms",
                ..
            })
        ));

        let mut bad_startup = policy.clone();
        bad_startup.startup_timeout_ms = 100;
        assert!(matches!(
            bad_startup.validate(),
            Err(ConfigError::Validation {
                field: "db_driver_lifecycle.startup_timeout_ms",
                ..
            })
        ));

        let mut bad_rss = policy.clone();
        bad_rss.max_helper_rss_mib = Some(8);
        assert!(matches!(
            bad_rss.validate(),
            Err(ConfigError::Validation {
                field: "db_driver_lifecycle.max_helper_rss_mib",
                ..
            })
        ));

        let mut unlimited_rss = policy;
        unlimited_rss.max_helper_rss_mib = None;
        assert!(unlimited_rss.validate().is_ok());

        let toml_text = r#"
isolation_mode = "isolated_helper_process"
idle_hibernate_secs = 180
shutdown_grace_ms = 1500
startup_timeout_ms = 4000
hibernate_on_panel_close = false
max_helper_rss_mib = 512
"#;
        let parsed: DbDriverLifecyclePolicy =
            toml_edit::de::from_str(toml_text).expect("valid policy TOML must deserialize");
        assert_eq!(parsed.idle_hibernate_secs, 180);
        assert_eq!(parsed.shutdown_grace_ms, 1_500);
        assert_eq!(parsed.startup_timeout_ms, 4_000);
        assert!(!parsed.hibernate_on_panel_close);
        assert_eq!(parsed.max_helper_rss_mib, Some(512));
        assert!(parsed.validate().is_ok());

        let unknown_field = "unknown_knob = true\n";
        assert!(toml_edit::de::from_str::<DbDriverLifecyclePolicy>(unknown_field).is_err());
    }

    #[test]
    fn databases_document_roundtrips_driver_lifecycle_policy_preserving_comments() {
        let initial = "\
# Custom user comment above lifecycle
[db_driver_lifecycle]
# Keep this comment
idle_hibernate_secs = 240
hibernate_on_panel_close = false
";
        let mut doc = DatabasesDocument::from_toml_str(initial).expect("parse lifecycle doc");
        assert_eq!(doc.driver_lifecycle_policy().idle_hibernate_secs, 240);
        assert!(!doc.driver_lifecycle_policy().hibernate_on_panel_close);
        assert_eq!(
            doc.driver_lifecycle_policy().shutdown_grace_ms,
            DbDriverLifecyclePolicy::default().shutdown_grace_ms
        );

        let updated = DbDriverLifecyclePolicy {
            isolation_mode: DbDriverIsolationMode::IsolatedHelperProcess,
            idle_hibernate_secs: 120,
            shutdown_grace_ms: 1_500,
            startup_timeout_ms: 3_000,
            hibernate_on_panel_close: true,
            max_helper_rss_mib: Some(512),
        };
        doc.set_driver_lifecycle_policy(&updated)
            .expect("update lifecycle policy");
        let rendered = doc.to_toml_string();
        assert!(rendered.contains("# Custom user comment above lifecycle"));
        assert!(rendered.contains("# Keep this comment"));
        assert!(rendered.contains("max_helper_rss_mib = 512"));

        let reparsed = DatabasesDocument::from_toml_str(&rendered).expect("reparse updated doc");
        assert_eq!(reparsed.driver_lifecycle_policy(), &updated);

        let invalid = "\
[db_driver_lifecycle]
idle_hibernate_secs = 5
";
        assert!(matches!(
            DatabasesDocument::from_toml_str(invalid),
            Err(ConfigError::Validation {
                field: "db_driver_lifecycle.idle_hibernate_secs",
                ..
            })
        ));
    }
}
