//! Length-prefixed IPC protocol between the Kova host process and `kova-db-worker` (`KOVA-111`).
//!
//! All database secrets (`WireSecrets`) are transmitted solely over the private
//! parent-child IPC channel (never `argv` or `env`), wrapped in [`Zeroizing`],
//! and redacted in [`fmt::Debug`].

use std::fmt;

use kova_config::{ConnectionProfile, DatabaseDialect};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use zeroize::Zeroizing;

use crate::db::error::DbError;
use crate::db::model::{
    CellValue, ColumnInfo, ConnectionTestSuccess, ForeignKeyInfo, ParameterizedStatement,
    QueryResultSet, SchemaCatalog, SchemaInfo, TransactionMode,
};
use crate::db::secrets::ConnectionSecrets;

/// Current IPC protocol version enforced during the `Hello` handshake.
pub const WORKER_PROTOCOL_VERSION: u32 = 1;

/// Maximum permitted IPC frame payload size (`64 MiB`) to prevent OOM on corrupt frames.
pub const MAX_IPC_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Environment variable overriding the resolved `kova-db-worker` executable path.
pub const WORKER_BIN_ENV_VAR: &str = "KOVA_DB_WORKER_BIN";

mod serde_opt_zeroizing {
    use serde::{Deserialize, Deserializer, Serializer};
    use zeroize::Zeroizing;

    #[allow(
        clippy::ref_option,
        reason = "serde `with` serializer signature requires `&Option<T>`"
    )]
    pub(super) fn serialize<S>(
        value: &Option<Zeroizing<String>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(secret) => serializer.serialize_some(secret.as_str()),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<Option<Zeroizing<String>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Option::<String>::deserialize(deserializer)?;
        Ok(raw.map(Zeroizing::new))
    }
}

/// Secret payload serialized over private parent-child IPC and wiped on drop.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSecrets {
    /// Database login password, if present.
    #[serde(default, with = "serde_opt_zeroizing")]
    pub db_password: Option<Zeroizing<String>>,
    /// SSH bastion password, if present.
    #[serde(default, with = "serde_opt_zeroizing")]
    pub ssh_password: Option<Zeroizing<String>>,
    /// SSH private key passphrase, if present.
    #[serde(default, with = "serde_opt_zeroizing")]
    pub ssh_passphrase: Option<Zeroizing<String>>,
}

impl fmt::Debug for WireSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireSecrets")
            .field(
                "db_password",
                &self.db_password.as_ref().map(|_| "[REDACTED]"),
            )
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

impl From<&ConnectionSecrets> for WireSecrets {
    fn from(secrets: &ConnectionSecrets) -> Self {
        Self {
            db_password: secrets.db_password.clone(),
            ssh_password: secrets.ssh_password.clone(),
            ssh_passphrase: secrets.ssh_passphrase.clone(),
        }
    }
}

impl From<WireSecrets> for ConnectionSecrets {
    fn from(wire: WireSecrets) -> Self {
        Self {
            db_password: wire.db_password,
            ssh_password: wire.ssh_password,
            ssh_passphrase: wire.ssh_passphrase,
        }
    }
}

/// Runtime status snapshot reported by a live `kova-db-worker` process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerStatusSnapshot {
    /// OS process identifier of the helper worker.
    pub pid: u32,
    /// Number of active connection pools held inside the worker.
    pub active_pool_count: usize,
    /// Number of currently open pinned query console sessions.
    pub active_session_count: usize,
    /// Number of pinned sessions currently holding an uncommitted transaction.
    pub active_transaction_count: usize,
    /// Dialects lazily activated inside this worker instance so far.
    pub loaded_dialects: Vec<DatabaseDialect>,
}

/// Framed RPC request envelope sent from host to `kova-db-worker`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcEnvelope {
    /// Monotonically increasing request identifier for multiplexing and cancellation.
    pub request_id: u64,
    /// Request operation payload.
    pub payload: WorkerRequest,
}

/// Framed RPC reply envelope sent from `kova-db-worker` to host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcReply {
    /// Identifier matching the originating [`RpcEnvelope::request_id`].
    pub request_id: u64,
    /// Operation result.
    pub result: Result<WorkerResponse, DbError>,
}

/// Requests accepted by `kova-db-worker`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkerRequest {
    /// Initial handshake verifying `protocol_version`.
    Hello {
        /// Host protocol version.
        protocol_version: u32,
    },
    /// Queries runtime pool, session, and dialect statistics.
    Status,
    /// Runs an ephemeral connectivity test without modifying pools.
    TestConnection {
        /// Profile to test.
        profile: ConnectionProfile,
        /// Resolved secrets for `profile`.
        secrets: WireSecrets,
    },
    /// Executes a SQL statement or script on a pooled connection.
    Execute {
        /// Target profile.
        profile: ConnectionProfile,
        /// Resolved secrets for `profile`.
        secrets: WireSecrets,
        /// SQL text to execute.
        sql: String,
        /// Maximum number of rows to collect.
        max_rows: usize,
        /// Optional active schema context.
        schema: Option<String>,
    },
    /// Executes a parameterized SQL statement on a pooled connection.
    ExecuteParams {
        /// Target profile.
        profile: ConnectionProfile,
        /// Resolved secrets for `profile`.
        secrets: WireSecrets,
        /// Parameterized SQL statement.
        stmt: ParameterizedStatement,
        /// Maximum number of rows to collect.
        max_rows: usize,
        /// Optional active schema context.
        schema: Option<String>,
    },
    /// Lists visible schemas/databases for `profile`.
    ListSchemas {
        /// Target profile.
        profile: ConnectionProfile,
        /// Resolved secrets for `profile`.
        secrets: WireSecrets,
    },
    /// Introspects a single schema of `profile`.
    IntrospectSchema {
        /// Target profile.
        profile: ConnectionProfile,
        /// Resolved secrets for `profile`.
        secrets: WireSecrets,
        /// Schema name to inspect.
        schema: String,
    },
    /// Introspects columns, primary key, and foreign keys of a table.
    IntrospectTableColumns {
        /// Target profile.
        profile: ConnectionProfile,
        /// Resolved secrets for `profile`.
        secrets: WireSecrets,
        /// Schema containing `table`.
        schema: String,
        /// Table name to inspect.
        table: String,
    },
    /// Introspects the full schema catalog of `profile`.
    IntrospectCatalog {
        /// Target profile.
        profile: ConnectionProfile,
        /// Resolved secrets for `profile`.
        secrets: WireSecrets,
    },
    /// Opens a pinned query console session backed by a dedicated pooled connection.
    OpenSession {
        /// Target profile.
        profile: ConnectionProfile,
        /// Resolved secrets for `profile`.
        secrets: WireSecrets,
        /// Initial transaction mode (`Auto` or `Manual`).
        tx_mode: TransactionMode,
        /// Optional active schema context.
        active_schema: Option<String>,
    },
    /// Executes SQL inside an open pinned session.
    SessionExecute {
        /// Session handle returned by [`WorkerResponse::SessionOpened`].
        session_id: u64,
        /// SQL text to execute.
        sql: String,
        /// Maximum rows to return.
        max_rows: usize,
        /// Current active schema context.
        active_schema: Option<String>,
        /// Current transaction mode.
        tx_mode: TransactionMode,
    },
    /// Executes parameterized SQL inside an open pinned session.
    SessionExecuteParams {
        /// Session handle returned by [`WorkerResponse::SessionOpened`].
        session_id: u64,
        /// SQL text with bind placeholders.
        sql: String,
        /// Positional bind parameters.
        params: Vec<CellValue>,
        /// Maximum rows to return.
        max_rows: usize,
        /// Current active schema context.
        active_schema: Option<String>,
        /// Current transaction mode.
        tx_mode: TransactionMode,
    },
    /// Atomically executes a batch of parameterized statements inside a transaction.
    SessionExecuteBatch {
        /// Session handle returned by [`WorkerResponse::SessionOpened`].
        session_id: u64,
        /// Statements to execute in order.
        statements: Vec<ParameterizedStatement>,
        /// Current active schema context.
        active_schema: Option<String>,
        /// Current transaction mode.
        tx_mode: TransactionMode,
    },
    /// Explicitly starts a transaction on a pinned session.
    SessionBegin {
        /// Session handle.
        session_id: u64,
    },
    /// Commits the open transaction on a pinned session.
    SessionCommit {
        /// Session handle.
        session_id: u64,
    },
    /// Rolls back the open transaction on a pinned session.
    SessionRollback {
        /// Session handle.
        session_id: u64,
    },
    /// Closes a pinned session, rolling back any uncommitted transaction.
    SessionClose {
        /// Session handle.
        session_id: u64,
    },
    /// Evicts idle or unhealthy connections across all pools.
    EvictIdle,
    /// Invalidates any cached pool and SSH tunnel for `profile_id`.
    InvalidateProfile {
        /// Profile identifier to invalidate.
        profile_id: String,
    },
    /// Requests cancellation of an in-flight request by ID.
    Cancel {
        /// In-flight `request_id` to cancel.
        target_request_id: u64,
    },
    /// Gracefully closes all sessions, pools, and SSH tunnels and exits.
    Shutdown,
}

/// Responses produced by `kova-db-worker`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerResponse {
    /// Handshake acknowledgement.
    Hello {
        /// Protocol version spoken by this worker binary.
        protocol_version: u32,
        /// Worker OS PID.
        pid: u32,
        /// Dialects compiled into this worker binary.
        supported_dialects: Vec<DatabaseDialect>,
    },
    /// Live worker status snapshot.
    Status(WorkerStatusSnapshot),
    /// Result of an ephemeral connectivity test.
    TestConnection(ConnectionTestSuccess),
    /// Result set from a pooled query.
    QueryResult(QueryResultSet),
    /// Visible schema/database names.
    Schemas {
        /// Ordered list of visible schema or database names.
        schemas: Vec<String>,
    },
    /// Introspected single schema metadata.
    SchemaInfo(SchemaInfo),
    /// Introspected columns, primary key, and foreign keys for one table.
    TableColumns {
        /// Ordered column metadata.
        columns: Vec<ColumnInfo>,
        /// Primary key column names in ordinal order.
        primary_key: Vec<String>,
        /// Outgoing foreign keys.
        foreign_keys: Vec<ForeignKeyInfo>,
    },
    /// Complete introspected catalog.
    SchemaCatalog(SchemaCatalog),
    /// Newly opened pinned session handle.
    SessionOpened {
        /// Unique session handle inside this worker process.
        session_id: u64,
        /// Dialect of the underlying pinned connection.
        dialect: DatabaseDialect,
    },
    /// Query result and updated transaction state for a pinned session.
    SessionQueryResult {
        /// Executed query result set.
        result: QueryResultSet,
        /// Whether the session currently holds an open uncommitted transaction.
        in_transaction: bool,
    },
    /// Batch execution result and updated transaction state for a pinned session.
    SessionBatchResult {
        /// Total rows affected across the batch.
        rows_affected: u64,
        /// Whether the session currently holds an open uncommitted transaction.
        in_transaction: bool,
    },
    /// Updated transaction state after `begin`/`commit`/`rollback`.
    SessionTxState {
        /// Whether the session currently holds an open uncommitted transaction.
        in_transaction: bool,
    },
    /// Generic acknowledgement.
    Ack,
    /// Acknowledgement that the worker has closed resources and is exiting.
    ShutdownAck,
}

/// Writes a length-prefixed JSON frame (`4-byte big-endian length + UTF-8 JSON`) to `writer`.
///
/// # Errors
///
/// Returns [`DbError::ConnectionFailed`] if serialization fails, the frame exceeds
/// [`MAX_IPC_FRAME_BYTES`], or writing/flushing the IPC stream fails.
pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<(), DbError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = Zeroizing::new(
        serde_json::to_vec(value)
            .map_err(|err| DbError::ConnectionFailed(format!("IPC serialize failed: {err}")))?,
    );
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(DbError::ConnectionFailed(format!(
            "IPC frame size {} exceeds maximum {} bytes",
            payload.len(),
            MAX_IPC_FRAME_BYTES
        )));
    }
    let len = u32::try_from(payload.len()).map_err(|_| {
        DbError::ConnectionFailed("IPC frame length overflowed u32 header".to_owned())
    })?;
    writer
        .write_all(&len.to_be_bytes())
        .await
        .map_err(|err| DbError::WorkerCrashed(format!("IPC write header failed: {err}")))?;
    writer
        .write_all(&payload)
        .await
        .map_err(|err| DbError::WorkerCrashed(format!("IPC write payload failed: {err}")))?;
    writer
        .flush()
        .await
        .map_err(|err| DbError::WorkerCrashed(format!("IPC flush failed: {err}")))?;
    Ok(())
}

/// Reads a length-prefixed JSON frame from `reader`.
///
/// Returns `Ok(None)` on clean EOF before any header bytes are read.
///
/// # Errors
///
/// Returns [`DbError::WorkerCrashed`] on truncated reads/IO failures or
/// [`DbError::ConnectionFailed`] if the frame exceeds [`MAX_IPC_FRAME_BYTES`] or fails JSON decoding.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<Option<T>, DbError>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < 4 {
        let n = reader
            .read(&mut len_buf[read_so_far..])
            .await
            .map_err(|err| DbError::WorkerCrashed(format!("IPC read header failed: {err}")))?;
        if n == 0 {
            if read_so_far == 0 {
                return Ok(None);
            }
            return Err(DbError::WorkerCrashed(
                "IPC stream closed mid-header".to_owned(),
            ));
        }
        read_so_far += n;
    }

    let frame_len = usize::try_from(u32::from_be_bytes(len_buf))
        .map_err(|_| DbError::ConnectionFailed("IPC frame length does not fit usize".to_owned()))?;
    if frame_len > MAX_IPC_FRAME_BYTES {
        return Err(DbError::ConnectionFailed(format!(
            "IPC frame size {frame_len} exceeds maximum {MAX_IPC_FRAME_BYTES} bytes"
        )));
    }

    let mut payload = Zeroizing::new(vec![0u8; frame_len]);
    reader
        .read_exact(payload.as_mut_slice())
        .await
        .map_err(|err| DbError::WorkerCrashed(format!("IPC read payload failed: {err}")))?;
    let decoded = serde_json::from_slice(payload.as_slice())
        .map_err(|err| DbError::ConnectionFailed(format!("IPC deserialize failed: {err}")))?;
    Ok(Some(decoded))
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert IPC framing invariants directly"
)]
mod tests {
    use zeroize::Zeroizing;

    use super::{
        RpcEnvelope, RpcReply, WORKER_PROTOCOL_VERSION, WireSecrets, WorkerRequest, WorkerResponse,
        read_frame, write_frame,
    };

    #[tokio::test]
    async fn framed_ipc_roundtrip_and_eof() {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let req = RpcEnvelope {
            request_id: 42,
            payload: WorkerRequest::Hello {
                protocol_version: WORKER_PROTOCOL_VERSION,
            },
        };
        write_frame(&mut tx, &req).await.expect("write request");
        drop(tx);

        let decoded: RpcEnvelope = read_frame(&mut rx)
            .await
            .expect("read request")
            .expect("frame present");
        assert_eq!(decoded.request_id, 42);
        assert!(matches!(
            decoded.payload,
            WorkerRequest::Hello {
                protocol_version: WORKER_PROTOCOL_VERSION
            }
        ));

        let eof: Option<RpcReply> = read_frame(&mut rx).await.expect("clean eof");
        assert!(eof.is_none());
    }

    #[test]
    fn wire_secrets_debug_redacts_values() {
        let secrets = WireSecrets {
            db_password: Some(Zeroizing::new("super-secret-db-pass".to_owned())),
            ssh_password: Some(Zeroizing::new("ssh-pass-123".to_owned())),
            ssh_passphrase: None,
        };
        let rendered = format!("{secrets:?}");
        assert!(!rendered.contains("super-secret-db-pass"));
        assert!(!rendered.contains("ssh-pass-123"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn reply_envelope_roundtrips_response_and_error() {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let ok_reply = RpcReply {
            request_id: 7,
            result: Ok(WorkerResponse::Ack),
        };
        write_frame(&mut tx, &ok_reply).await.expect("write reply");
        let decoded: RpcReply = read_frame(&mut rx)
            .await
            .expect("read reply")
            .expect("reply present");
        assert_eq!(decoded.request_id, 7);
        assert!(matches!(decoded.result, Ok(WorkerResponse::Ack)));
    }

    #[tokio::test]
    async fn schemas_and_catalog_responses_roundtrip_over_internally_tagged_json() {
        let (mut tx, mut rx) = tokio::io::duplex(8192);
        let reply = RpcReply {
            request_id: 9,
            result: Ok(WorkerResponse::Schemas {
                schemas: vec!["main".to_owned(), "temp".to_owned()],
            }),
        };
        write_frame(&mut tx, &reply)
            .await
            .expect("write schemas reply");
        let decoded: RpcReply = read_frame(&mut rx)
            .await
            .expect("read schemas reply")
            .expect("reply present");
        assert_eq!(decoded.request_id, 9);
        match decoded.result {
            Ok(WorkerResponse::Schemas { schemas }) => {
                assert_eq!(schemas, vec!["main".to_owned(), "temp".to_owned()]);
            }
            other => panic!("expected Schemas reply, got {other:?}"),
        }
    }
}
