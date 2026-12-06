//! Domain models for schema introspection, query results, transactions, and cancellation.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use kova_config::DatabaseDialect;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::db::error::DbError;

/// Complete introspected schema catalog for a connected database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaCatalog {
    /// Dialect of the inspected database.
    pub dialect: DatabaseDialect,
    /// Server version string reported by the database engine.
    pub server_version: Option<String>,
    /// Schemas (or databases/namespaces) discovered in the catalog.
    pub schemas: Vec<SchemaInfo>,
}

impl SchemaCatalog {
    /// Looks up a table by optional schema and table name.
    #[must_use]
    pub fn find_table(&self, schema: Option<&str>, table_name: &str) -> Option<&TableInfo> {
        if let Some(schema_name) = schema {
            return self
                .schemas
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(schema_name))
                .and_then(|s| {
                    s.tables
                        .iter()
                        .find(|t| t.name.eq_ignore_ascii_case(table_name))
                });
        }
        self.schemas.iter().find_map(|s| {
            s.tables
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(table_name))
        })
    }
}

/// Introspected objects belonging to a single database schema or namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaInfo {
    /// Schema name (e.g. `public`, `main`, or MySQL schema name).
    pub name: String,
    /// Base tables in this schema.
    pub tables: Vec<TableInfo>,
    /// Views (and materialized views where applicable) in this schema.
    pub views: Vec<ViewInfo>,
    /// Indexes defined on tables in this schema.
    pub indexes: Vec<IndexInfo>,
    /// Sequences defined in this schema.
    pub sequences: Vec<SequenceInfo>,
    /// Stored functions and procedures in this schema.
    pub functions: Vec<FunctionInfo>,
}

/// Metadata for a database table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableInfo {
    /// Owning schema name.
    pub schema: String,
    /// Table name.
    pub name: String,
    /// Approximate row count from catalog statistics (when available).
    pub estimated_rows: Option<u64>,
    /// Ordered columns of the table.
    pub columns: Vec<ColumnInfo>,
    /// Column names forming the primary key in ordinal order.
    pub primary_key: Vec<String>,
    /// Outgoing foreign key constraints on this table.
    pub foreign_keys: Vec<ForeignKeyInfo>,
}

/// Metadata for a column in a table or view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnInfo {
    /// Column name.
    pub name: String,
    /// Dialect-reported SQL data type string.
    pub data_type: String,
    /// Whether `NULL` values are permitted.
    pub nullable: bool,
    /// Whether this column participates in the table's primary key.
    pub is_primary_key: bool,
    /// Optional outgoing foreign key target if this column references another table.
    pub foreign_key: Option<ForeignKeyRef>,
    /// Default value SQL expression, if any.
    pub default_expr: Option<String>,
    /// 1-based ordinal position within the table or view.
    pub ordinal_position: u32,
}

/// Single-column foreign key reference attached to [`ColumnInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKeyRef {
    /// Optional constraint name.
    pub constraint_name: Option<String>,
    /// Target schema name.
    pub target_schema: String,
    /// Target table name.
    pub target_table: String,
    /// Target column name.
    pub target_column: String,
    /// Referential `ON DELETE` action (e.g. `CASCADE`, `SET NULL`).
    pub on_delete: Option<String>,
    /// Referential `ON UPDATE` action.
    pub on_update: Option<String>,
}

/// Table-level foreign key constraint descriptor (supports single and composite keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKeyInfo {
    /// Optional constraint name.
    pub constraint_name: Option<String>,
    /// Local referencing column names in key order.
    pub columns: Vec<String>,
    /// Referenced schema name.
    pub target_schema: String,
    /// Referenced table name.
    pub target_table: String,
    /// Referenced column names in key order.
    pub target_columns: Vec<String>,
    /// Referential `ON DELETE` action.
    pub on_delete: Option<String>,
    /// Referential `ON UPDATE` action.
    pub on_update: Option<String>,
}

/// Metadata for a SQL view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewInfo {
    /// Owning schema name.
    pub schema: String,
    /// View name.
    pub name: String,
    /// View SQL definition (`SELECT ...` or `CREATE VIEW ...`), when exposed by catalog.
    pub definition: Option<String>,
    /// Columns exposed by the view.
    pub columns: Vec<ColumnInfo>,
}

/// Metadata for a database index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexInfo {
    /// Owning schema name.
    pub schema: String,
    /// Index name.
    pub name: String,
    /// Indexed table name.
    pub table_name: String,
    /// Whether the index enforces uniqueness.
    pub is_unique: bool,
    /// Whether this index backs the table's primary key.
    pub is_primary: bool,
    /// Index access method / type (e.g. `btree`, `hash`, `gin`).
    pub method: Option<String>,
    /// Indexed column names or expressions in key order.
    pub columns: Vec<String>,
}

/// Metadata for a database sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceInfo {
    /// Owning schema name.
    pub schema: String,
    /// Sequence name.
    pub name: String,
    /// Sequence integer data type (e.g. `bigint`).
    pub data_type: String,
    /// Increment step.
    pub increment_by: i64,
    /// Minimum sequence value.
    pub min_value: Option<i64>,
    /// Maximum sequence value.
    pub max_value: Option<i64>,
    /// Configured start value.
    pub start_value: Option<i64>,
}

/// Distinguishes stored functions from stored procedures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FunctionKind {
    /// SQL function returning a scalar or set/table value.
    Function,
    /// Stored procedure (`CALL ...`).
    Procedure,
}

/// Metadata for a stored function or procedure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionInfo {
    /// Owning schema name.
    pub schema: String,
    /// Routine name.
    pub name: String,
    /// Formatted argument signature (without outer parentheses or with signature text).
    pub args_signature: String,
    /// Declared return type (or `"void"` / `""` for procedures).
    pub return_type: String,
    /// Implementation language (e.g. `sql`, `plpgsql`), if known.
    pub language: Option<String>,
    /// Whether this routine is a function or a procedure.
    pub kind: FunctionKind,
}

/// Database object kind for DDL generation (`KOVA-067` / `KOVA-066`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DbObjectKind {
    /// Base table (`CREATE TABLE ...`).
    Table,
    /// View (`CREATE VIEW ...`).
    View,
    /// Index (`CREATE [UNIQUE] INDEX ...`).
    Index,
    /// Sequence (`CREATE SEQUENCE ...`).
    Sequence,
    /// Stored function (`CREATE FUNCTION ...`).
    Function,
    /// Stored procedure (`CREATE PROCEDURE ...`).
    Procedure,
}

/// Scope selector for incremental schema refresh in the Database Explorer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IntrospectionScope {
    /// List only schema names.
    Schemas,
    /// Introspect all objects within a single schema.
    SchemaObjects(String),
    /// Introspect columns and keys of a single table.
    TableColumns {
        /// Schema containing the table.
        schema: String,
        /// Target table name.
        table: String,
    },
    /// Introspect the entire database catalog.
    FullCatalog,
}

/// Typed representation of a single result cell returned by a SQL query or passed as a bind parameter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CellValue {
    /// SQL `NULL`.
    Null,
    /// Boolean value.
    Bool(bool),
    /// Signed 64-bit integer.
    I64(i64),
    /// Unsigned 64-bit integer.
    U64(u64),
    /// 64-bit floating-point number.
    F64(f64),
    /// Arbitrary-precision decimal formatted losslessly as text.
    Decimal(String),
    /// UTF-8 text string.
    Text(String),
    /// Raw binary byte buffer (`BLOB` / `BYTEA`).
    Bytes(Vec<u8>),
    /// JSON or JSONB document text.
    Json(String),
    /// Calendar date (`YYYY-MM-DD`).
    Date(String),
    /// Time of day (`HH:MM:SS[.ffffff]`).
    Time(String),
    /// Date and time timestamp (ISO-8601 / RFC-3339 or engine format).
    Timestamp(String),
    /// UUID formatted in standard hyphenated form.
    Uuid(String),
}

impl CellValue {
    /// Returns `true` if this cell represents SQL `NULL`.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Formats the cell value losslessly for data export (CSV, JSON text fallback, SQL, Markdown).
    #[must_use]
    pub fn to_export_string(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Bool(v) => v.to_string(),
            Self::I64(v) => v.to_string(),
            Self::U64(v) => v.to_string(),
            Self::F64(v) => v.to_string(),
            Self::Decimal(s)
            | Self::Text(s)
            | Self::Json(s)
            | Self::Date(s)
            | Self::Time(s)
            | Self::Timestamp(s)
            | Self::Uuid(s) => s.clone(),
            Self::Bytes(bytes) => encode_hex_prefixed(bytes),
        }
    }
}

impl fmt::Display for CellValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("NULL"),
            Self::Bool(v) => write!(f, "{v}"),
            Self::I64(v) => write!(f, "{v}"),
            Self::U64(v) => write!(f, "{v}"),
            Self::F64(v) => write!(f, "{v}"),
            Self::Decimal(s)
            | Self::Text(s)
            | Self::Json(s)
            | Self::Date(s)
            | Self::Time(s)
            | Self::Timestamp(s)
            | Self::Uuid(s) => f.write_str(s),
            Self::Bytes(bytes) => {
                if bytes.len() <= 32 {
                    f.write_str(&encode_hex_prefixed(bytes))
                } else {
                    write!(f, "<{} bytes>", bytes.len())
                }
            }
        }
    }
}

fn encode_hex_prefixed(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

/// Column descriptor attached to a [`QueryResultSet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultColumn {
    /// Column alias or name in the result set.
    pub name: String,
    /// Dialect type name (e.g. `int4`, `varchar`, `TEXT`).
    pub type_name: String,
    /// Whether values in this column may be `NULL`.
    pub nullable: bool,
    /// Source table name when known from driver metadata or catalog lookup.
    pub table_name: Option<String>,
    /// Whether this column is part of the source table's primary key.
    pub is_primary_key: bool,
}

/// Result set returned by executing a SQL statement or batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryResultSet {
    /// Result column metadata.
    pub columns: Vec<ResultColumn>,
    /// Result rows (each row has `columns.len()` cells).
    pub rows: Vec<Vec<CellValue>>,
    /// Number of rows affected by DML (`INSERT`/`UPDATE`/`DELETE`), when applicable.
    pub rows_affected: Option<u64>,
    /// Wall-clock query execution duration in milliseconds.
    pub execution_time_ms: u64,
    /// `true` if rows were capped at `max_rows` and additional rows existed.
    pub truncated: bool,
    /// Non-fatal server or driver warnings.
    pub warnings: Vec<String>,
}

impl QueryResultSet {
    /// Enriches column `is_primary_key` and `table_name` metadata from a [`SchemaCatalog`].
    ///
    /// Useful when the wire protocol or driver (such as `SQLite` or `PostgreSQL` queries
    /// with aliases) does not report table primary-key flags directly.
    pub fn enrich_from_catalog(
        &mut self,
        schema: Option<&str>,
        table_hint: Option<&str>,
        catalog: &SchemaCatalog,
    ) {
        for col in &mut self.columns {
            if col.table_name.is_none()
                && let Some(hint) = table_hint
            {
                col.table_name = Some(hint.to_owned());
            }
            if let Some(table_name) = col.table_name.as_deref()
                && let Some(table_info) = catalog.find_table(schema, table_name)
                && let Some(cat_col) = table_info
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&col.name))
            {
                if cat_col.is_primary_key {
                    col.is_primary_key = true;
                }
                if col.type_name.is_empty() {
                    col.type_name.clone_from(&cat_col.data_type);
                }
                col.nullable = cat_col.nullable;
            }
        }
    }
}

/// Parameterized SQL statement used for safe cell-edit batches (`KOVA-069`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParameterizedStatement {
    /// SQL text containing dialect placeholders (`$1, $2` for PG, `?` for SQLite/MySQL).
    pub sql: String,
    /// Ordered parameter values bound to the placeholders.
    pub params: Vec<CellValue>,
}

/// Transaction commit policy for a query console session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TransactionMode {
    /// Each statement auto-commits immediately (default).
    #[default]
    Auto,
    /// Statements run inside an explicit transaction until `commit()` or `rollback()`.
    Manual,
}

/// Native server-side cancellation callback invoked when [`QueryCancelHandle::cancel`] runs.
pub(crate) type CancelHookFuture = Pin<Box<dyn Future<Output = Result<(), DbError>> + Send>>;

pub(crate) type CancelHookFn = Box<dyn FnOnce() -> CancelHookFuture + Send>;

/// Cloneable cancellation signal for an in-flight database operation or query.
///
/// Built on `tokio::sync::watch` (matching `HttpCancelToken`) with an optional
/// native driver interrupt hook (`CancelToken` in `PostgreSQL`, `KILL QUERY` in
/// `MySQL`/`MariaDB`, `sqlite3_interrupt` in `SQLite`).
#[derive(Clone)]
pub struct QueryCancelHandle {
    tx: Arc<watch::Sender<bool>>,
    hook: Arc<Mutex<Option<CancelHookFn>>>,
}

impl fmt::Debug for QueryCancelHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueryCancelHandle")
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl Default for QueryCancelHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl QueryCancelHandle {
    /// Creates a new handle in the non-cancelled state.
    #[must_use]
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            hook: Arc::new(Mutex::new(None)),
        }
    }

    /// Marks the handle as cancelled and invokes any registered native driver interrupt hook.
    ///
    /// Note: if the registered hook returns an async future (such as sending a `PostgreSQL`
    /// `CancelToken` packet or `MySQL` `KILL QUERY`), callers that want to await server-side
    /// cancellation can use [`Self::cancel_async`]. Calling synchronous `cancel()` still fires
    /// the watch channel immediately and spawns the async hook if a Tokio runtime is active.
    pub fn cancel(&self) {
        self.tx.send_replace(true);
        if let Some(hook) = self.take_hook() {
            let fut = hook();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                drop(handle.spawn(async move {
                    drop(fut.await);
                }));
            }
        }
    }

    /// Marks the handle as cancelled and awaits any registered native driver interrupt hook.
    ///
    /// # Errors
    ///
    /// Returns any [`DbError`] reported by the driver's native cancel request.
    pub async fn cancel_async(&self) -> Result<(), DbError> {
        self.tx.send_replace(true);
        if let Some(hook) = self.take_hook() {
            hook().await?;
        }
        Ok(())
    }

    /// Returns `true` if [`Self::cancel`] or [`Self::cancel_async`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    /// Subscribes to cancellation state updates for `tokio::select!`.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.tx.subscribe()
    }

    /// Registers a one-shot native driver interrupt hook.
    ///
    /// If the handle was already cancelled before registration, the hook is invoked immediately.
    #[cfg(feature = "db-drivers")]
    pub(crate) fn set_cancel_hook(&self, hook: CancelHookFn) {
        if self.is_cancelled() {
            let fut = hook();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                drop(handle.spawn(async move {
                    drop(fut.await);
                }));
            }
            return;
        }
        if let Ok(mut guard) = self.hook.lock() {
            *guard = Some(hook);
        }
    }

    /// Clears any registered native interrupt hook (for example after query completion).
    #[cfg(feature = "db-drivers")]
    pub(crate) fn clear_cancel_hook(&self) {
        if let Ok(mut guard) = self.hook.lock() {
            *guard = None;
        }
    }

    fn take_hook(&self) -> Option<CancelHookFn> {
        self.hook.lock().ok().and_then(|mut guard| guard.take())
    }
}

/// Summary returned by a successful connection test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionTestSuccess {
    /// Target database dialect.
    pub dialect: DatabaseDialect,
    /// Server version banner returned by the engine.
    pub server_version: Option<String>,
    /// Round-trip connect + ping latency in milliseconds.
    pub latency_ms: u64,
}
