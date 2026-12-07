//! Error types for the database connection engine (`kova_tools::db`).

use kova_config::ConfigError;
use serde::{Deserialize, Serialize};

/// Unified error type returned by database configuration, secret storage,
/// SSH tunneling, connection pooling, query execution, and schema introspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum DbError {
    /// Failed to read, parse, or write `databases.toml` configuration.
    #[error("database configuration error: {0}")]
    Config(String),

    /// Input profile, query, identifier, or parameter validation failed.
    #[error("validation error: {0}")]
    Validation(String),

    /// Authentication failed (wrong credentials, missing prompt secret, or rejected key).
    #[error("authentication failed: {0}")]
    AuthFailed(String),

    /// Network, socket, file open, or protocol handshake failure.
    #[error("connection failed: {0}")]
    ConnectionFailed(String),

    /// TLS/SSL configuration, certificate loading, or verification failure.
    #[error("TLS error: {0}")]
    TlsError(String),

    /// Failed to establish or maintain the `OpenSSH` bastion tunnel.
    #[error("SSH tunnel failed: {0}")]
    SshTunnelFailed(String),

    /// SQL statement execution or preparation failed on the server or driver.
    #[error("query failed: {message}")]
    QueryFailed {
        /// Human-readable error message from the database engine.
        message: String,
        /// Optional SQLSTATE error code (for example `42P01` or `23505`).
        sql_state: Option<String>,
        /// Optional 1-based line number of the error in the SQL text.
        line: Option<u32>,
        /// Optional 1-based column number of the error in the SQL text.
        column: Option<u32>,
        /// Optional 1-based character position of the error in the SQL text.
        position: Option<u32>,
        /// Optional server hint explaining how to fix the query.
        hint: Option<String>,
        /// Optional extended server detail message.
        detail: Option<String>,
    },

    /// Operation was cancelled via [`crate::db::QueryCancelHandle`].
    #[error("operation cancelled")]
    Cancelled,

    /// Operation exceeded the configured connect or query timeout.
    #[error("operation timed out: {0}")]
    Timeout(String),

    /// Mutating SQL or write operation was blocked because `profile.read_only` is `true`.
    #[error("read-only violation: {0}")]
    ReadOnlyViolation(String),

    /// Requested operation is not supported by the target database dialect or driver.
    #[error("unsupported operation: {0}")]
    UnsupportedOperation(String),

    /// OS secret store (macOS Keychain or Linux Secret Service) is unavailable or failed.
    #[error("secret store unavailable: {0}")]
    SecretStoreUnavailable(String),

    /// Isolated `kova-db-worker` binary is missing, non-executable, or failed to spawn.
    #[error("database driver worker unavailable: {0}")]
    WorkerUnavailable(String),

    /// Isolated `kova-db-worker` reported an incompatible IPC protocol version.
    #[error("incompatible database driver worker protocol (expected v{expected}, got v{actual})")]
    IncompatibleWorker {
        /// Protocol version required by this Kova host process.
        expected: u32,
        /// Protocol version reported by the helper process.
        actual: u32,
    },

    /// Isolated `kova-db-worker` failed to complete startup handshake within `startup_timeout_ms`.
    #[error("database driver worker startup timed out: {0}")]
    StartupTimeout(String),

    /// Isolated `kova-db-worker` exited unexpectedly or closed IPC mid-operation.
    #[error("database driver worker crashed: {0}")]
    WorkerCrashed(String),
}

impl DbError {
    /// Constructs a [`DbError::QueryFailed`] with only a message.
    #[must_use]
    pub fn query(message: impl Into<String>) -> Self {
        Self::QueryFailed {
            message: message.into(),
            sql_state: None,
            line: None,
            column: None,
            position: None,
            hint: None,
            detail: None,
        }
    }
}

impl From<ConfigError> for DbError {
    fn from(err: ConfigError) -> Self {
        match err {
            ConfigError::Validation { field, reason } => {
                Self::Validation(format!("{field}: {reason}"))
            }
            other => Self::Config(other.to_string()),
        }
    }
}
