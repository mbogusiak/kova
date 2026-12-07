//! Dialect-aware schema catalog introspection for `SQLite`, `PostgreSQL`, `MySQL`, and `MariaDB`.

use std::collections::{BTreeMap, HashMap};

use kova_config::DatabaseDialect;

use crate::db::driver::DbConnection;
use crate::db::error::DbError;
use crate::db::model::{
    CellValue, ColumnInfo, ForeignKeyInfo, ForeignKeyRef, FunctionInfo, FunctionKind, IndexInfo,
    QueryCancelHandle, SchemaCatalog, SchemaInfo, SequenceInfo, TableInfo, ViewInfo,
};

const INTROSPECT_ROW_LIMIT: usize = 100_000;

/// Lists visible user schemas / databases for the connected engine.
///
/// # Errors
///
/// Propagates [`DbError`] if the catalog query fails or is cancelled.
pub(crate) async fn list_schemas(
    conn: &dyn DbConnection,
    cancel: &QueryCancelHandle,
) -> Result<Vec<String>, DbError> {
    match conn.dialect() {
        DatabaseDialect::Sqlite => list_sqlite_schemas(conn, cancel).await,
        DatabaseDialect::Postgres => list_postgres_schemas(conn, cancel).await,
        DatabaseDialect::MySql | DatabaseDialect::MariaDb => list_mysql_schemas(conn, cancel).await,
        DatabaseDialect::MongoDb => list_mongodb_databases(conn, cancel).await,
        DatabaseDialect::Redis => list_redis_keyspaces(conn, cancel).await,
    }
}

/// Introspects all objects (tables, views, indexes, sequences, functions) inside `schema`.
///
/// # Errors
///
/// Propagates [`DbError`] if catalog queries fail or are cancelled.
pub(crate) async fn introspect_schema(
    conn: &dyn DbConnection,
    schema: &str,
    cancel: &QueryCancelHandle,
) -> Result<SchemaInfo, DbError> {
    match conn.dialect() {
        DatabaseDialect::Sqlite => introspect_sqlite_schema(conn, schema, cancel).await,
        DatabaseDialect::Postgres => introspect_postgres_schema(conn, schema, cancel).await,
        DatabaseDialect::MySql | DatabaseDialect::MariaDb => {
            introspect_mysql_schema(conn, schema, cancel).await
        }
        DatabaseDialect::MongoDb => introspect_mongodb_database(conn, schema, cancel).await,
        DatabaseDialect::Redis => introspect_redis_keyspace(conn, schema, cancel).await,
    }
}

/// Introspects columns, primary key order, and foreign keys of a single table.
///
/// # Errors
///
/// Propagates [`DbError`] if catalog queries fail or are cancelled.
pub(crate) async fn introspect_table_columns(
    conn: &dyn DbConnection,
    schema: &str,
    table: &str,
    cancel: &QueryCancelHandle,
) -> Result<(Vec<ColumnInfo>, Vec<String>, Vec<ForeignKeyInfo>), DbError> {
    match conn.dialect() {
        DatabaseDialect::Sqlite => {
            introspect_sqlite_table_details(conn, schema, table, cancel).await
        }
        DatabaseDialect::Postgres => {
            let info = introspect_postgres_schema(conn, schema, cancel).await?;
            let found = info
                .tables
                .into_iter()
                .find(|t| t.name == table)
                .ok_or_else(|| {
                    DbError::Validation(format!("table `{schema}.{table}` not found"))
                })?;
            Ok((found.columns, found.primary_key, found.foreign_keys))
        }
        DatabaseDialect::MySql | DatabaseDialect::MariaDb => {
            let info = introspect_mysql_schema(conn, schema, cancel).await?;
            let found = info
                .tables
                .into_iter()
                .find(|t| t.name == table)
                .ok_or_else(|| {
                    DbError::Validation(format!("table `{schema}.{table}` not found"))
                })?;
            Ok((found.columns, found.primary_key, found.foreign_keys))
        }
        DatabaseDialect::MongoDb => {
            introspect_mongodb_collection_fields(conn, schema, table, cancel).await
        }
        DatabaseDialect::Redis => introspect_redis_key_columns(conn, schema, table, cancel).await,
    }
}

/// Introspects the full database catalog across all visible schemas.
///
/// # Errors
///
/// Propagates [`DbError`] if any schema query fails or is cancelled.
pub(crate) async fn introspect_catalog(
    conn: &dyn DbConnection,
    cancel: &QueryCancelHandle,
) -> Result<SchemaCatalog, DbError> {
    let schema_names = list_schemas(conn, cancel).await?;
    let mut schemas = Vec::with_capacity(schema_names.len());
    for name in schema_names {
        schemas.push(introspect_schema(conn, &name, cancel).await?);
    }
    Ok(SchemaCatalog {
        dialect: conn.dialect(),
        server_version: conn.server_version().map(str::to_owned),
        schemas,
    })
}

// ---------------------------------------------------------------------------
// SQLite introspection
// ---------------------------------------------------------------------------

async fn list_sqlite_schemas(
    conn: &dyn DbConnection,
    cancel: &QueryCancelHandle,
) -> Result<Vec<String>, DbError> {
    let res = conn
        .execute("PRAGMA database_list", INTROSPECT_ROW_LIMIT, None, cancel)
        .await?;
    let mut schemas = Vec::new();
    for row in &res.rows {
        if let Some(name) = cell_as_opt_string(row.get(1))
            && name != "temp"
        {
            schemas.push(name);
        }
    }
    if schemas.is_empty() {
        schemas.push("main".to_owned());
    }
    Ok(schemas)
}

async fn introspect_sqlite_schema(
    conn: &dyn DbConnection,
    schema: &str,
    cancel: &QueryCancelHandle,
) -> Result<SchemaInfo, DbError> {
    let q_schema = DatabaseDialect::Sqlite.quote_ident(schema);
    let master_sql = format!(
        "SELECT type, name, sql FROM {q_schema}.sqlite_master \
         WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
         ORDER BY name"
    );
    let master = conn
        .execute(&master_sql, INTROSPECT_ROW_LIMIT, None, cancel)
        .await?;

    let mut tables = Vec::new();
    let mut views = Vec::new();
    let mut indexes = Vec::new();

    for row in &master.rows {
        let obj_type = cell_as_opt_string(row.first()).unwrap_or_default();
        let name = cell_as_opt_string(row.get(1)).unwrap_or_default();
        let definition = cell_as_opt_string(row.get(2));
        if name.is_empty() {
            continue;
        }

        if obj_type == "table" {
            let (columns, primary_key, foreign_keys) =
                introspect_sqlite_table_details(conn, schema, &name, cancel).await?;
            let table_indexes =
                introspect_sqlite_table_indexes(conn, schema, &name, cancel).await?;
            indexes.extend(table_indexes);
            tables.push(TableInfo {
                schema: schema.to_owned(),
                name,
                estimated_rows: None,
                columns,
                primary_key,
                foreign_keys,
            });
        } else if obj_type == "view" {
            let view_cols =
                introspect_sqlite_table_columns_only(conn, schema, &name, cancel).await?;
            views.push(ViewInfo {
                schema: schema.to_owned(),
                name,
                definition,
                columns: view_cols,
            });
        }
    }

    Ok(SchemaInfo {
        name: schema.to_owned(),
        tables,
        views,
        indexes,
        sequences: Vec::new(),
        functions: Vec::new(),
    })
}

async fn introspect_sqlite_table_columns_only(
    conn: &dyn DbConnection,
    schema: &str,
    table: &str,
    cancel: &QueryCancelHandle,
) -> Result<Vec<ColumnInfo>, DbError> {
    let q_schema = DatabaseDialect::Sqlite.quote_ident(schema);
    let q_table = DatabaseDialect::Sqlite.quote_ident(table);
    let sql = format!("PRAGMA {q_schema}.table_info({q_table})");
    let res = conn
        .execute(&sql, INTROSPECT_ROW_LIMIT, None, cancel)
        .await?;

    let mut cols = Vec::with_capacity(res.rows.len());
    for row in &res.rows {
        let cid = cell_as_i64(row.first()).unwrap_or(0);
        let name = cell_as_opt_string(row.get(1)).unwrap_or_default();
        let data_type = cell_as_opt_string(row.get(2)).unwrap_or_default();
        let notnull = cell_as_i64(row.get(3)).unwrap_or(0) != 0;
        let default_expr = cell_as_opt_string(row.get(4));
        let pk_ord = cell_as_i64(row.get(5)).unwrap_or(0);

        cols.push(ColumnInfo {
            name,
            data_type,
            nullable: !notnull && pk_ord == 0,
            is_primary_key: pk_ord > 0,
            foreign_key: None,
            default_expr,
            ordinal_position: u32::try_from(cid.saturating_add(1)).unwrap_or(1),
        });
    }
    Ok(cols)
}

#[derive(Clone)]
struct SqliteFkEntry {
    seq: i64,
    from: String,
    target_table: String,
    to: String,
    on_update: Option<String>,
    on_delete: Option<String>,
}

async fn introspect_sqlite_table_details(
    conn: &dyn DbConnection,
    schema: &str,
    table: &str,
    cancel: &QueryCancelHandle,
) -> Result<(Vec<ColumnInfo>, Vec<String>, Vec<ForeignKeyInfo>), DbError> {
    let q_schema = DatabaseDialect::Sqlite.quote_ident(schema);
    let q_table = DatabaseDialect::Sqlite.quote_ident(table);

    let info_sql = format!("PRAGMA {q_schema}.table_info({q_table})");
    let info_res = conn
        .execute(&info_sql, INTROSPECT_ROW_LIMIT, None, cancel)
        .await?;

    let mut columns = Vec::with_capacity(info_res.rows.len());
    let mut pk_pairs: Vec<(i64, String)> = Vec::new();

    for row in &info_res.rows {
        let cid = cell_as_i64(row.first()).unwrap_or(0);
        let name = cell_as_opt_string(row.get(1)).unwrap_or_default();
        let data_type = cell_as_opt_string(row.get(2)).unwrap_or_default();
        let notnull = cell_as_i64(row.get(3)).unwrap_or(0) != 0;
        let default_expr = cell_as_opt_string(row.get(4));
        let pk_ord = cell_as_i64(row.get(5)).unwrap_or(0);

        if pk_ord > 0 {
            pk_pairs.push((pk_ord, name.clone()));
        }

        columns.push(ColumnInfo {
            name,
            data_type,
            nullable: !notnull && pk_ord == 0,
            is_primary_key: pk_ord > 0,
            foreign_key: None,
            default_expr,
            ordinal_position: u32::try_from(cid.saturating_add(1)).unwrap_or(1),
        });
    }

    pk_pairs.sort_by_key(|(ord, _)| *ord);
    let primary_key: Vec<String> = pk_pairs.into_iter().map(|(_, name)| name).collect();

    let fk_sql = format!("PRAGMA {q_schema}.foreign_key_list({q_table})");
    let fk_res = conn
        .execute(&fk_sql, INTROSPECT_ROW_LIMIT, None, cancel)
        .await?;

    let mut grouped: BTreeMap<i64, Vec<SqliteFkEntry>> = BTreeMap::new();
    for row in &fk_res.rows {
        let id = cell_as_i64(row.first()).unwrap_or(0);
        let seq = cell_as_i64(row.get(1)).unwrap_or(0);
        let target_table = cell_as_opt_string(row.get(2)).unwrap_or_default();
        let from = cell_as_opt_string(row.get(3)).unwrap_or_default();
        let to = cell_as_opt_string(row.get(4)).unwrap_or_default();
        let on_update =
            cell_as_opt_string(row.get(5)).filter(|s| !s.eq_ignore_ascii_case("NO ACTION"));
        let on_delete =
            cell_as_opt_string(row.get(6)).filter(|s| !s.eq_ignore_ascii_case("NO ACTION"));

        grouped.entry(id).or_default().push(SqliteFkEntry {
            seq,
            from,
            target_table,
            to,
            on_update,
            on_delete,
        });
    }

    let mut foreign_keys = Vec::with_capacity(grouped.len());
    for (fk_id, mut entries) in grouped {
        entries.sort_by_key(|e| e.seq);
        let target_table = entries
            .first()
            .map(|e| e.target_table.clone())
            .unwrap_or_default();
        let on_delete = entries.first().and_then(|e| e.on_delete.clone());
        let on_update = entries.first().and_then(|e| e.on_update.clone());
        let constraint_name = Some(format!("fk_{table}_{fk_id}"));

        let mut local_cols = Vec::with_capacity(entries.len());
        let mut target_cols = Vec::with_capacity(entries.len());

        for entry in entries {
            local_cols.push(entry.from.clone());
            target_cols.push(entry.to.clone());
            if let Some(col) = columns.iter_mut().find(|c| c.name == entry.from) {
                col.foreign_key = Some(ForeignKeyRef {
                    constraint_name: constraint_name.clone(),
                    target_schema: schema.to_owned(),
                    target_table: target_table.clone(),
                    target_column: entry.to,
                    on_delete: on_delete.clone(),
                    on_update: on_update.clone(),
                });
            }
        }

        foreign_keys.push(ForeignKeyInfo {
            constraint_name,
            columns: local_cols,
            target_schema: schema.to_owned(),
            target_table,
            target_columns: target_cols,
            on_delete,
            on_update,
        });
    }

    Ok((columns, primary_key, foreign_keys))
}

async fn introspect_sqlite_table_indexes(
    conn: &dyn DbConnection,
    schema: &str,
    table: &str,
    cancel: &QueryCancelHandle,
) -> Result<Vec<IndexInfo>, DbError> {
    let q_schema = DatabaseDialect::Sqlite.quote_ident(schema);
    let q_table = DatabaseDialect::Sqlite.quote_ident(table);
    let list_sql = format!("PRAGMA {q_schema}.index_list({q_table})");
    let list_res = conn
        .execute(&list_sql, INTROSPECT_ROW_LIMIT, None, cancel)
        .await?;

    let mut indexes = Vec::with_capacity(list_res.rows.len());
    for row in &list_res.rows {
        let idx_name = cell_as_opt_string(row.get(1)).unwrap_or_default();
        if idx_name.is_empty() {
            continue;
        }
        let is_unique = cell_as_i64(row.get(2)).unwrap_or(0) != 0;
        let origin = cell_as_opt_string(row.get(3)).unwrap_or_default();
        let is_primary = origin == "pk";

        let q_idx = DatabaseDialect::Sqlite.quote_ident(&idx_name);
        let cols_sql = format!("PRAGMA {q_schema}.index_info({q_idx})");
        let cols_res = conn
            .execute(&cols_sql, INTROSPECT_ROW_LIMIT, None, cancel)
            .await?;

        let mut indexed_cols = Vec::with_capacity(cols_res.rows.len());
        for col_row in &cols_res.rows {
            if let Some(col_name) = cell_as_opt_string(col_row.get(2)) {
                indexed_cols.push(col_name);
            }
        }

        indexes.push(IndexInfo {
            schema: schema.to_owned(),
            name: idx_name,
            table_name: table.to_owned(),
            is_unique,
            is_primary,
            method: Some("btree".to_owned()),
            columns: indexed_cols,
        });
    }
    Ok(indexes)
}

// ---------------------------------------------------------------------------
// PostgreSQL introspection
// ---------------------------------------------------------------------------

pub(crate) const PG_LIST_SCHEMAS_SQL: &str = "\
    SELECT schema_name \
    FROM information_schema.schemata \
    WHERE schema_name NOT LIKE 'pg_toast%' \
      AND schema_name NOT LIKE 'pg_temp_%' \
      AND schema_name NOT IN ('pg_catalog', 'information_schema') \
    ORDER BY schema_name";

pub(crate) const PG_TABLES_SQL: &str = "\
    SELECT c.relname, GREATEST(c.reltuples::bigint, 0) AS estimated_rows \
    FROM pg_catalog.pg_class c \
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') \
    ORDER BY c.relname";

pub(crate) const PG_COLUMNS_SQL: &str = "\
    SELECT table_name, column_name, data_type, is_nullable, column_default, ordinal_position \
    FROM information_schema.columns \
    WHERE table_schema = $1 \
    ORDER BY table_name, ordinal_position";

pub(crate) const PG_PRIMARY_KEYS_SQL: &str = "\
    SELECT tc.relname AS table_name, a.attname AS column_name, u.ord \
    FROM pg_catalog.pg_index i \
    JOIN pg_catalog.pg_class tc ON tc.oid = i.indrelid \
    JOIN pg_catalog.pg_namespace n ON n.oid = tc.relnamespace \
    CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY AS u(attnum, ord) \
    JOIN pg_catalog.pg_attribute a ON a.attrelid = tc.oid AND a.attnum = u.attnum \
    WHERE n.nspname = $1 AND i.indisprimary \
    ORDER BY tc.relname, u.ord";

pub(crate) const PG_FOREIGN_KEYS_SQL: &str = "\
    SELECT c.conname, src.relname AS table_name, \
           sa.attname AS local_col, tn.nspname AS target_schema, \
           tgt.relname AS target_table, ta.attname AS target_col, \
           c.confdeltype::text, c.confupdtype::text, u.ord \
    FROM pg_catalog.pg_constraint c \
    JOIN pg_catalog.pg_class src ON src.oid = c.conrelid \
    JOIN pg_catalog.pg_namespace sn ON sn.oid = src.relnamespace \
    JOIN pg_catalog.pg_class tgt ON tgt.oid = c.confrelid \
    JOIN pg_catalog.pg_namespace tn ON tn.oid = tgt.relnamespace \
    CROSS JOIN LATERAL unnest(c.conkey, c.confkey) WITH ORDINALITY AS u(connum, confnum, ord) \
    JOIN pg_catalog.pg_attribute sa ON sa.attrelid = src.oid AND sa.attnum = u.connum \
    JOIN pg_catalog.pg_attribute ta ON ta.attrelid = tgt.oid AND ta.attnum = u.confnum \
    WHERE sn.nspname = $1 AND c.contype = 'f' \
    ORDER BY src.relname, c.conname, u.ord";

pub(crate) const PG_VIEWS_SQL: &str = "\
    SELECT viewname, definition \
    FROM pg_catalog.pg_views \
    WHERE schemaname = $1 \
    ORDER BY viewname";

pub(crate) const PG_INDEXES_SQL: &str = "\
    SELECT ic.relname AS index_name, tc.relname AS table_name, \
           i.indisunique, i.indisprimary, am.amname AS method, \
           COALESCE(a.attname, pg_catalog.pg_get_indexdef(ic.oid, u.ord::int, true)) AS col_expr, \
           u.ord \
    FROM pg_catalog.pg_index i \
    JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
    JOIN pg_catalog.pg_class tc ON tc.oid = i.indrelid \
    JOIN pg_catalog.pg_namespace n ON n.oid = tc.relnamespace \
    JOIN pg_catalog.pg_am am ON am.oid = ic.relam \
    CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY AS u(attnum, ord) \
    LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = tc.oid AND a.attnum = u.attnum AND u.attnum > 0 \
    WHERE n.nspname = $1 \
    ORDER BY tc.relname, ic.relname, u.ord";

pub(crate) const PG_SEQUENCES_SQL: &str = "\
    SELECT sequence_name, data_type, increment, minimum_value, maximum_value, start_value \
    FROM information_schema.sequences \
    WHERE sequence_schema = $1 \
    ORDER BY sequence_name";

pub(crate) const PG_FUNCTIONS_SQL: &str = "\
    SELECT p.proname, pg_catalog.pg_get_function_identity_arguments(p.oid), \
           COALESCE(pg_catalog.pg_get_function_result(p.oid), ''), \
           l.lanname, p.prokind::text \
    FROM pg_catalog.pg_proc p \
    JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
    JOIN pg_catalog.pg_language l ON l.oid = p.prolang \
    WHERE n.nspname = $1 AND p.prokind IN ('f', 'p') \
    ORDER BY p.proname";

async fn list_postgres_schemas(
    conn: &dyn DbConnection,
    cancel: &QueryCancelHandle,
) -> Result<Vec<String>, DbError> {
    let res = conn
        .execute(PG_LIST_SCHEMAS_SQL, INTROSPECT_ROW_LIMIT, None, cancel)
        .await?;
    Ok(res
        .rows
        .iter()
        .filter_map(|r| cell_as_opt_string(r.first()))
        .collect())
}

async fn run_schema_query(
    conn: &dyn DbConnection,
    sql: &str,
    schema_param: &[CellValue; 1],
    cancel: &QueryCancelHandle,
) -> Result<crate::db::model::QueryResultSet, DbError> {
    conn.execute_params(sql, schema_param, INTROSPECT_ROW_LIMIT, None, cancel)
        .await
}

async fn introspect_postgres_schema(
    conn: &dyn DbConnection,
    schema: &str,
    cancel: &QueryCancelHandle,
) -> Result<SchemaInfo, DbError> {
    let schema_param = [CellValue::Text(schema.to_owned())];

    let tables_res = run_schema_query(conn, PG_TABLES_SQL, &schema_param, cancel).await?;
    let cols_res = run_schema_query(conn, PG_COLUMNS_SQL, &schema_param, cancel).await?;
    let pk_res = run_schema_query(conn, PG_PRIMARY_KEYS_SQL, &schema_param, cancel).await?;
    let fk_res = run_schema_query(conn, PG_FOREIGN_KEYS_SQL, &schema_param, cancel).await?;
    let views_res = run_schema_query(conn, PG_VIEWS_SQL, &schema_param, cancel).await?;
    let idx_res = run_schema_query(conn, PG_INDEXES_SQL, &schema_param, cancel).await?;
    let seq_res = run_schema_query(conn, PG_SEQUENCES_SQL, &schema_param, cancel).await?;
    let routines_res = run_schema_query(conn, PG_FUNCTIONS_SQL, &schema_param, cancel).await?;

    let mut cols_by_rel = parse_pg_columns_by_relation(&cols_res.rows);
    let mut pk_by_table = parse_pg_primary_keys(&pk_res.rows);
    let mut fks_by_table = parse_pg_foreign_keys(&fk_res.rows);

    let tables = tables_res
        .rows
        .iter()
        .map(|row| {
            let name = cell_as_opt_string(row.first()).unwrap_or_default();
            let estimated_rows = cell_as_i64(row.get(1)).and_then(|v| u64::try_from(v).ok());
            let mut columns = cols_by_rel.remove(&name).unwrap_or_default();
            let primary_key = pk_by_table.remove(&name).unwrap_or_default();
            let foreign_keys = fks_by_table.remove(&name).unwrap_or_default();
            attach_pk_and_fk_to_columns(&mut columns, &primary_key, &foreign_keys);
            TableInfo {
                schema: schema.to_owned(),
                name,
                estimated_rows,
                columns,
                primary_key,
                foreign_keys,
            }
        })
        .collect();

    let views = parse_views_rows(schema, &views_res.rows, &mut cols_by_rel);
    let indexes = parse_pg_indexes(schema, &idx_res.rows);
    let sequences = parse_pg_sequences(schema, &seq_res.rows);
    let functions = parse_pg_functions(schema, &routines_res.rows);

    Ok(SchemaInfo {
        name: schema.to_owned(),
        tables,
        views,
        indexes,
        sequences,
        functions,
    })
}

fn parse_pg_columns_by_relation(rows: &[Vec<CellValue>]) -> HashMap<String, Vec<ColumnInfo>> {
    let mut cols_by_rel: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
    for row in rows {
        let rel = cell_as_opt_string(row.first()).unwrap_or_default();
        let col_name = cell_as_opt_string(row.get(1)).unwrap_or_default();
        let data_type = cell_as_opt_string(row.get(2)).unwrap_or_default();
        let nullable =
            cell_as_opt_string(row.get(3)).is_some_and(|v| v.eq_ignore_ascii_case("YES"));
        let default_expr = cell_as_opt_string(row.get(4));
        let ordinal_position = u32::try_from(cell_as_i64(row.get(5)).unwrap_or(1)).unwrap_or(1);

        cols_by_rel.entry(rel).or_default().push(ColumnInfo {
            name: col_name,
            data_type,
            nullable,
            is_primary_key: false,
            foreign_key: None,
            default_expr,
            ordinal_position,
        });
    }
    cols_by_rel
}

fn parse_pg_primary_keys(rows: &[Vec<CellValue>]) -> HashMap<String, Vec<String>> {
    let mut pk_by_table: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let tbl = cell_as_opt_string(row.first()).unwrap_or_default();
        let col = cell_as_opt_string(row.get(1)).unwrap_or_default();
        if !tbl.is_empty() && !col.is_empty() {
            pk_by_table.entry(tbl).or_default().push(col);
        }
    }
    pk_by_table
}

fn parse_pg_foreign_keys(rows: &[Vec<CellValue>]) -> HashMap<String, Vec<ForeignKeyInfo>> {
    let mut fk_groups: BTreeMap<(String, String), ForeignKeyInfo> = BTreeMap::new();
    for row in rows {
        let cname = cell_as_opt_string(row.first()).unwrap_or_default();
        let tbl = cell_as_opt_string(row.get(1)).unwrap_or_default();
        let local_col = cell_as_opt_string(row.get(2)).unwrap_or_default();
        let target_schema = cell_as_opt_string(row.get(3)).unwrap_or_default();
        let target_table = cell_as_opt_string(row.get(4)).unwrap_or_default();
        let target_col = cell_as_opt_string(row.get(5)).unwrap_or_default();
        let on_delete = pg_fk_action(cell_as_opt_string(row.get(6)).as_deref());
        let on_update = pg_fk_action(cell_as_opt_string(row.get(7)).as_deref());

        let entry = fk_groups
            .entry((tbl, cname.clone()))
            .or_insert_with(|| ForeignKeyInfo {
                constraint_name: Some(cname),
                columns: Vec::new(),
                target_schema,
                target_table,
                target_columns: Vec::new(),
                on_delete,
                on_update,
            });
        entry.columns.push(local_col);
        entry.target_columns.push(target_col);
    }

    let mut fks_by_table: HashMap<String, Vec<ForeignKeyInfo>> = HashMap::new();
    for ((tbl, _), fk) in fk_groups {
        fks_by_table.entry(tbl).or_default().push(fk);
    }
    fks_by_table
}

fn parse_pg_indexes(schema: &str, rows: &[Vec<CellValue>]) -> Vec<IndexInfo> {
    let mut idx_map: BTreeMap<(String, String), IndexInfo> = BTreeMap::new();
    for row in rows {
        let idx_name = cell_as_opt_string(row.first()).unwrap_or_default();
        let tbl_name = cell_as_opt_string(row.get(1)).unwrap_or_default();
        let is_unique = cell_as_bool(row.get(2)).unwrap_or(false);
        let is_primary = cell_as_bool(row.get(3)).unwrap_or(false);
        let method = cell_as_opt_string(row.get(4));
        let col_expr = cell_as_opt_string(row.get(5)).unwrap_or_default();

        let entry = idx_map
            .entry((tbl_name.clone(), idx_name.clone()))
            .or_insert_with(|| IndexInfo {
                schema: schema.to_owned(),
                name: idx_name,
                table_name: tbl_name,
                is_unique,
                is_primary,
                method,
                columns: Vec::new(),
            });
        if !col_expr.is_empty() {
            entry.columns.push(col_expr);
        }
    }
    idx_map.into_values().collect()
}

fn parse_pg_sequences(schema: &str, rows: &[Vec<CellValue>]) -> Vec<SequenceInfo> {
    rows.iter()
        .map(|row| {
            let name = cell_as_opt_string(row.first()).unwrap_or_default();
            let data_type = cell_as_opt_string(row.get(1)).unwrap_or_else(|| "bigint".to_owned());
            let increment_by = cell_as_opt_string(row.get(2))
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(1);
            let min_value = cell_as_opt_string(row.get(3)).and_then(|s| s.parse::<i64>().ok());
            let max_value = cell_as_opt_string(row.get(4)).and_then(|s| s.parse::<i64>().ok());
            let start_value = cell_as_opt_string(row.get(5)).and_then(|s| s.parse::<i64>().ok());
            SequenceInfo {
                schema: schema.to_owned(),
                name,
                data_type,
                increment_by,
                min_value,
                max_value,
                start_value,
            }
        })
        .collect()
}

fn parse_pg_functions(schema: &str, rows: &[Vec<CellValue>]) -> Vec<FunctionInfo> {
    rows.iter()
        .map(|row| {
            let name = cell_as_opt_string(row.first()).unwrap_or_default();
            let args_signature = cell_as_opt_string(row.get(1)).unwrap_or_default();
            let return_type = cell_as_opt_string(row.get(2)).unwrap_or_default();
            let language = cell_as_opt_string(row.get(3));
            let kind = match cell_as_opt_string(row.get(4)).as_deref() {
                Some("p") => FunctionKind::Procedure,
                _ => FunctionKind::Function,
            };
            FunctionInfo {
                schema: schema.to_owned(),
                name,
                args_signature,
                return_type,
                language,
                kind,
            }
        })
        .collect()
}

fn pg_fk_action(code: Option<&str>) -> Option<String> {
    match code {
        Some("c") => Some("CASCADE".to_owned()),
        Some("n") => Some("SET NULL".to_owned()),
        Some("d") => Some("SET DEFAULT".to_owned()),
        Some("r") => Some("RESTRICT".to_owned()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// MySQL / MariaDB introspection
// ---------------------------------------------------------------------------

pub(crate) const MYSQL_LIST_SCHEMAS_SQL: &str = "\
    SELECT SCHEMA_NAME \
    FROM information_schema.SCHEMATA \
    WHERE SCHEMA_NAME NOT IN ('information_schema', 'performance_schema', 'mysql', 'sys') \
    ORDER BY SCHEMA_NAME";

pub(crate) const MYSQL_TABLES_SQL: &str = "\
    SELECT TABLE_NAME, TABLE_ROWS \
    FROM information_schema.TABLES \
    WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE' \
    ORDER BY TABLE_NAME";

pub(crate) const MYSQL_COLUMNS_SQL: &str = "\
    SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY, COLUMN_DEFAULT, ORDINAL_POSITION \
    FROM information_schema.COLUMNS \
    WHERE TABLE_SCHEMA = ? \
    ORDER BY TABLE_NAME, ORDINAL_POSITION";

pub(crate) const MYSQL_FOREIGN_KEYS_SQL: &str = "\
    SELECT k.CONSTRAINT_NAME, k.TABLE_NAME, k.COLUMN_NAME, \
           k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, \
           rc.DELETE_RULE, rc.UPDATE_RULE \
    FROM information_schema.KEY_COLUMN_USAGE k \
    LEFT JOIN information_schema.REFERENTIAL_CONSTRAINTS rc \
      ON rc.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
     AND rc.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
     AND rc.TABLE_NAME = k.TABLE_NAME \
    WHERE k.TABLE_SCHEMA = ? AND k.REFERENCED_TABLE_NAME IS NOT NULL \
    ORDER BY k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION";

pub(crate) const MYSQL_VIEWS_SQL: &str = "\
    SELECT TABLE_NAME, VIEW_DEFINITION \
    FROM information_schema.VIEWS \
    WHERE TABLE_SCHEMA = ? \
    ORDER BY TABLE_NAME";

pub(crate) const MYSQL_INDEXES_SQL: &str = "\
    SELECT TABLE_NAME, INDEX_NAME, NON_UNIQUE, INDEX_TYPE, COLUMN_NAME, SEQ_IN_INDEX \
    FROM information_schema.STATISTICS \
    WHERE TABLE_SCHEMA = ? \
    ORDER BY TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX";

pub(crate) const MYSQL_ROUTINES_SQL: &str = "\
    SELECT ROUTINE_NAME, ROUTINE_TYPE, COALESCE(DTD_IDENTIFIER, ''), EXTERNAL_LANGUAGE \
    FROM information_schema.ROUTINES \
    WHERE ROUTINE_SCHEMA = ? \
    ORDER BY ROUTINE_NAME";

async fn list_mysql_schemas(
    conn: &dyn DbConnection,
    cancel: &QueryCancelHandle,
) -> Result<Vec<String>, DbError> {
    let res = conn
        .execute(MYSQL_LIST_SCHEMAS_SQL, INTROSPECT_ROW_LIMIT, None, cancel)
        .await?;
    Ok(res
        .rows
        .iter()
        .filter_map(|r| cell_as_opt_string(r.first()))
        .collect())
}

async fn introspect_mysql_schema(
    conn: &dyn DbConnection,
    schema: &str,
    cancel: &QueryCancelHandle,
) -> Result<SchemaInfo, DbError> {
    let schema_param = [CellValue::Text(schema.to_owned())];

    let tables_res = conn
        .execute_params(
            MYSQL_TABLES_SQL,
            &schema_param,
            INTROSPECT_ROW_LIMIT,
            None,
            cancel,
        )
        .await?;
    let cols_res = conn
        .execute_params(
            MYSQL_COLUMNS_SQL,
            &schema_param,
            INTROSPECT_ROW_LIMIT,
            None,
            cancel,
        )
        .await?;
    let fk_res = conn
        .execute_params(
            MYSQL_FOREIGN_KEYS_SQL,
            &schema_param,
            INTROSPECT_ROW_LIMIT,
            None,
            cancel,
        )
        .await?;
    let views_res = conn
        .execute_params(
            MYSQL_VIEWS_SQL,
            &schema_param,
            INTROSPECT_ROW_LIMIT,
            None,
            cancel,
        )
        .await?;
    let idx_res = conn
        .execute_params(
            MYSQL_INDEXES_SQL,
            &schema_param,
            INTROSPECT_ROW_LIMIT,
            None,
            cancel,
        )
        .await?;
    let routines_res = conn
        .execute_params(
            MYSQL_ROUTINES_SQL,
            &schema_param,
            INTROSPECT_ROW_LIMIT,
            None,
            cancel,
        )
        .await?;

    let (mut cols_by_rel, mut pk_by_table) = parse_mysql_columns(&cols_res.rows);
    let mut fks_by_table = parse_mysql_foreign_keys(&fk_res.rows);

    let tables = tables_res
        .rows
        .iter()
        .map(|row| {
            let name = cell_as_opt_string(row.first()).unwrap_or_default();
            let estimated_rows = cell_as_u64(row.get(1));
            let mut columns = cols_by_rel.remove(&name).unwrap_or_default();
            let primary_key = pk_by_table.remove(&name).unwrap_or_default();
            let foreign_keys = fks_by_table.remove(&name).unwrap_or_default();
            attach_pk_and_fk_to_columns(&mut columns, &primary_key, &foreign_keys);
            TableInfo {
                schema: schema.to_owned(),
                name,
                estimated_rows,
                columns,
                primary_key,
                foreign_keys,
            }
        })
        .collect();

    let views = parse_views_rows(schema, &views_res.rows, &mut cols_by_rel);
    let indexes = parse_mysql_indexes(schema, &idx_res.rows);
    let functions = parse_mysql_routines(schema, &routines_res.rows);

    Ok(SchemaInfo {
        name: schema.to_owned(),
        tables,
        views,
        indexes,
        sequences: Vec::new(),
        functions,
    })
}

fn parse_mysql_columns(
    rows: &[Vec<CellValue>],
) -> (
    HashMap<String, Vec<ColumnInfo>>,
    HashMap<String, Vec<String>>,
) {
    let mut cols_by_rel: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
    let mut pk_by_table: HashMap<String, Vec<String>> = HashMap::new();

    for row in rows {
        let rel = cell_as_opt_string(row.first()).unwrap_or_default();
        let col_name = cell_as_opt_string(row.get(1)).unwrap_or_default();
        let data_type = cell_as_opt_string(row.get(2)).unwrap_or_default();
        let nullable =
            cell_as_opt_string(row.get(3)).is_some_and(|v| v.eq_ignore_ascii_case("YES"));
        let is_pk = cell_as_opt_string(row.get(4)).is_some_and(|v| v.eq_ignore_ascii_case("PRI"));
        let default_expr = cell_as_opt_string(row.get(5));
        let ordinal_position = u32::try_from(cell_as_i64(row.get(6)).unwrap_or(1)).unwrap_or(1);

        if is_pk {
            pk_by_table
                .entry(rel.clone())
                .or_default()
                .push(col_name.clone());
        }

        cols_by_rel.entry(rel).or_default().push(ColumnInfo {
            name: col_name,
            data_type,
            nullable,
            is_primary_key: is_pk,
            foreign_key: None,
            default_expr,
            ordinal_position,
        });
    }

    (cols_by_rel, pk_by_table)
}

fn parse_mysql_foreign_keys(rows: &[Vec<CellValue>]) -> HashMap<String, Vec<ForeignKeyInfo>> {
    let mut fk_groups: BTreeMap<(String, String), ForeignKeyInfo> = BTreeMap::new();
    for row in rows {
        let cname = cell_as_opt_string(row.first()).unwrap_or_default();
        let tbl = cell_as_opt_string(row.get(1)).unwrap_or_default();
        let local_col = cell_as_opt_string(row.get(2)).unwrap_or_default();
        let target_schema = cell_as_opt_string(row.get(3)).unwrap_or_default();
        let target_table = cell_as_opt_string(row.get(4)).unwrap_or_default();
        let target_col = cell_as_opt_string(row.get(5)).unwrap_or_default();
        let on_delete = cell_as_opt_string(row.get(6)).filter(|s| {
            !s.eq_ignore_ascii_case("NO ACTION") && !s.eq_ignore_ascii_case("RESTRICT")
        });
        let on_update = cell_as_opt_string(row.get(7)).filter(|s| {
            !s.eq_ignore_ascii_case("NO ACTION") && !s.eq_ignore_ascii_case("RESTRICT")
        });

        let entry = fk_groups
            .entry((tbl, cname.clone()))
            .or_insert_with(|| ForeignKeyInfo {
                constraint_name: Some(cname),
                columns: Vec::new(),
                target_schema,
                target_table,
                target_columns: Vec::new(),
                on_delete,
                on_update,
            });
        entry.columns.push(local_col);
        entry.target_columns.push(target_col);
    }

    let mut fks_by_table: HashMap<String, Vec<ForeignKeyInfo>> = HashMap::new();
    for ((tbl, _), fk) in fk_groups {
        fks_by_table.entry(tbl).or_default().push(fk);
    }
    fks_by_table
}

fn parse_mysql_indexes(schema: &str, rows: &[Vec<CellValue>]) -> Vec<IndexInfo> {
    let mut idx_map: BTreeMap<(String, String), IndexInfo> = BTreeMap::new();
    for row in rows {
        let tbl_name = cell_as_opt_string(row.first()).unwrap_or_default();
        let idx_name = cell_as_opt_string(row.get(1)).unwrap_or_default();
        let non_unique = cell_as_i64(row.get(2)).unwrap_or(1) != 0;
        let method = cell_as_opt_string(row.get(3));
        let col_name = cell_as_opt_string(row.get(4)).unwrap_or_default();
        let is_primary = idx_name.eq_ignore_ascii_case("PRIMARY");

        let entry = idx_map
            .entry((tbl_name.clone(), idx_name.clone()))
            .or_insert_with(|| IndexInfo {
                schema: schema.to_owned(),
                name: idx_name,
                table_name: tbl_name,
                is_unique: !non_unique,
                is_primary,
                method,
                columns: Vec::new(),
            });
        if !col_name.is_empty() {
            entry.columns.push(col_name);
        }
    }
    idx_map.into_values().collect()
}

fn parse_mysql_routines(schema: &str, rows: &[Vec<CellValue>]) -> Vec<FunctionInfo> {
    rows.iter()
        .map(|row| {
            let name = cell_as_opt_string(row.first()).unwrap_or_default();
            let routine_type = cell_as_opt_string(row.get(1)).unwrap_or_default();
            let return_type = cell_as_opt_string(row.get(2)).unwrap_or_default();
            let language = cell_as_opt_string(row.get(3));
            let kind = if routine_type.eq_ignore_ascii_case("PROCEDURE") {
                FunctionKind::Procedure
            } else {
                FunctionKind::Function
            };
            FunctionInfo {
                schema: schema.to_owned(),
                name,
                args_signature: String::new(),
                return_type,
                language,
                kind,
            }
        })
        .collect()
}

fn parse_views_rows(
    schema: &str,
    rows: &[Vec<CellValue>],
    cols_by_rel: &mut HashMap<String, Vec<ColumnInfo>>,
) -> Vec<ViewInfo> {
    rows.iter()
        .map(|row| {
            let name = cell_as_opt_string(row.first()).unwrap_or_default();
            let definition = cell_as_opt_string(row.get(1));
            let columns = cols_by_rel.remove(&name).unwrap_or_default();
            ViewInfo {
                schema: schema.to_owned(),
                name,
                definition,
                columns,
            }
        })
        .collect()
}

fn attach_pk_and_fk_to_columns(
    columns: &mut [ColumnInfo],
    primary_key: &[String],
    foreign_keys: &[ForeignKeyInfo],
) {
    for col in columns.iter_mut() {
        if primary_key.iter().any(|pk| pk == &col.name) {
            col.is_primary_key = true;
        }
        for fk in foreign_keys {
            if let Some(pos) = fk.columns.iter().position(|c| c == &col.name) {
                let target_col = fk.target_columns.get(pos).cloned().unwrap_or_default();
                col.foreign_key = Some(ForeignKeyRef {
                    constraint_name: fk.constraint_name.clone(),
                    target_schema: fk.target_schema.clone(),
                    target_table: fk.target_table.clone(),
                    target_column: target_col,
                    on_delete: fk.on_delete.clone(),
                    on_update: fk.on_update.clone(),
                });
                break;
            }
        }
    }
}

fn cell_as_opt_string(cell: Option<&CellValue>) -> Option<String> {
    match cell {
        None | Some(CellValue::Null) => None,
        Some(
            CellValue::Text(s) | CellValue::Decimal(s) | CellValue::Json(s) | CellValue::Uuid(s),
        ) => Some(s.clone()),
        Some(other) => Some(other.to_export_string()),
    }
}

fn cell_as_i64(cell: Option<&CellValue>) -> Option<i64> {
    match cell {
        Some(CellValue::I64(i)) => Some(*i),
        Some(CellValue::U64(u)) => i64::try_from(*u).ok(),
        Some(CellValue::Text(s)) => s.parse::<i64>().ok(),
        _ => None,
    }
}

fn cell_as_u64(cell: Option<&CellValue>) -> Option<u64> {
    match cell {
        Some(CellValue::U64(u)) => Some(*u),
        Some(CellValue::I64(i)) => u64::try_from(*i).ok(),
        Some(CellValue::Text(s)) => s.parse::<u64>().ok(),
        _ => None,
    }
}

fn cell_as_bool(cell: Option<&CellValue>) -> Option<bool> {
    match cell {
        Some(CellValue::Bool(b)) => Some(*b),
        Some(CellValue::I64(i)) => Some(*i != 0),
        Some(CellValue::U64(u)) => Some(*u != 0),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// MongoDB introspection (databases, collections, bounded field sampling)
// ---------------------------------------------------------------------------

async fn list_mongodb_databases(
    conn: &dyn DbConnection,
    cancel: &QueryCancelHandle,
) -> Result<Vec<String>, DbError> {
    let res = conn
        .execute("show dbs", INTROSPECT_ROW_LIMIT, None, cancel)
        .await?;
    let mut dbs: Vec<String> = res
        .rows
        .iter()
        .filter_map(|row| cell_as_opt_string(row.first()))
        .filter(|name| !name.is_empty())
        .collect();
    dbs.sort();
    dbs.dedup();
    Ok(dbs)
}

async fn introspect_mongodb_database(
    conn: &dyn DbConnection,
    db_name: &str,
    cancel: &QueryCancelHandle,
) -> Result<SchemaInfo, DbError> {
    let res = conn
        .execute(
            "show collections",
            INTROSPECT_ROW_LIMIT,
            Some(db_name),
            cancel,
        )
        .await?;

    let mut tables = Vec::new();
    let mut indexes = Vec::new();

    for row in &res.rows {
        let Some(coll_name) = cell_as_opt_string(row.first()).filter(|n| !n.is_empty()) else {
            continue;
        };
        let (columns, primary_key, foreign_keys) =
            introspect_mongodb_collection_fields(conn, db_name, &coll_name, cancel).await?;
        let coll_indexes =
            introspect_mongodb_collection_indexes(conn, db_name, &coll_name, cancel).await;
        indexes.extend(coll_indexes);
        tables.push(TableInfo {
            schema: db_name.to_owned(),
            name: coll_name,
            estimated_rows: None,
            columns,
            primary_key,
            foreign_keys,
        });
    }

    tables.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(SchemaInfo {
        name: db_name.to_owned(),
        tables,
        views: Vec::new(),
        indexes,
        sequences: Vec::new(),
        functions: Vec::new(),
    })
}

async fn introspect_mongodb_collection_fields(
    conn: &dyn DbConnection,
    db_name: &str,
    collection: &str,
    cancel: &QueryCancelHandle,
) -> Result<(Vec<ColumnInfo>, Vec<String>, Vec<ForeignKeyInfo>), DbError> {
    let cmd = serde_json::json!({
        "find": collection,
        "limit": 5,
        "$db": db_name,
    })
    .to_string();
    let sample = conn.execute(&cmd, 5, Some(db_name), cancel).await?;

    let mut field_types: BTreeMap<String, String> = BTreeMap::new();
    field_types.insert("_id".to_owned(), "ObjectId".to_owned());

    for row in &sample.rows {
        if let Some(CellValue::Json(doc_json)) = row.get(1)
            && let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(doc_json)
        {
            for (k, v) in map {
                let kind = match v {
                    serde_json::Value::Null => "null",
                    serde_json::Value::Bool(_) => "bool",
                    serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => "int64",
                    serde_json::Value::Number(_) => "double",
                    serde_json::Value::String(_) if k == "_id" => "ObjectId",
                    serde_json::Value::String(_) => "string",
                    serde_json::Value::Array(_) => "array",
                    serde_json::Value::Object(_) => "document",
                };
                field_types.entry(k).or_insert_with(|| kind.to_owned());
            }
        }
    }

    let mut columns = Vec::with_capacity(field_types.len());
    if let Some(id_type) = field_types.remove("_id") {
        columns.push(ColumnInfo {
            name: "_id".to_owned(),
            data_type: id_type,
            nullable: false,
            is_primary_key: true,
            foreign_key: None,
            default_expr: None,
            ordinal_position: 1,
        });
    }
    for (idx, (name, data_type)) in field_types.into_iter().enumerate() {
        columns.push(ColumnInfo {
            name,
            data_type,
            nullable: true,
            is_primary_key: false,
            foreign_key: None,
            default_expr: None,
            ordinal_position: u32::try_from(idx + 2).unwrap_or(u32::MAX),
        });
    }

    Ok((columns, vec!["_id".to_owned()], Vec::new()))
}

async fn introspect_mongodb_collection_indexes(
    conn: &dyn DbConnection,
    db_name: &str,
    collection: &str,
    cancel: &QueryCancelHandle,
) -> Vec<IndexInfo> {
    let cmd = serde_json::json!({
        "listIndexes": collection,
        "$db": db_name,
    })
    .to_string();
    let Ok(res) = conn.execute(&cmd, 200, Some(db_name), cancel).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in &res.rows {
        let Some(CellValue::Json(raw)) = row.first() else {
            continue;
        };
        let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw)
        else {
            continue;
        };
        let Some(name) = map.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let is_primary = name == "_id_";
        let is_unique = is_primary
            || map
                .get("unique")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
        let columns: Vec<String> = map
            .get("key")
            .and_then(serde_json::Value::as_object)
            .map(|k| k.keys().cloned().collect())
            .unwrap_or_default();
        out.push(IndexInfo {
            schema: db_name.to_owned(),
            name: name.to_owned(),
            table_name: collection.to_owned(),
            is_unique,
            is_primary,
            method: Some("btree".to_owned()),
            columns,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Redis introspection (keyspaces, keys, TYPE, TTL)
// ---------------------------------------------------------------------------

async fn list_redis_keyspaces(
    conn: &dyn DbConnection,
    cancel: &QueryCancelHandle,
) -> Result<Vec<String>, DbError> {
    let res = conn.execute("INFO keyspace", 16, None, cancel).await?;
    let mut dbs = Vec::new();
    if let Some(info_text) = res.rows.first().and_then(|r| cell_as_opt_string(r.first())) {
        for line in info_text.lines() {
            let trimmed = line.trim();
            if let Some((prefix, _rest)) = trimmed.split_once(':')
                && let Some(digits) = prefix.strip_prefix("db")
                && digits.parse::<u16>().is_ok()
            {
                dbs.push(prefix.to_owned());
            }
        }
    }
    if dbs.is_empty() {
        dbs.push("db0".to_owned());
    }
    dbs.sort();
    dbs.dedup();
    Ok(dbs)
}

async fn introspect_redis_keyspace(
    conn: &dyn DbConnection,
    db_name: &str,
    cancel: &QueryCancelHandle,
) -> Result<SchemaInfo, DbError> {
    const REDIS_SCAN_PREVIEW_LIMIT: usize = 200;
    let res = conn
        .execute("KEYSPACE", REDIS_SCAN_PREVIEW_LIMIT, Some(db_name), cancel)
        .await?;

    let mut tables = Vec::with_capacity(res.rows.len());
    for row in &res.rows {
        let Some(key) = cell_as_opt_string(row.first()).filter(|k| !k.is_empty()) else {
            continue;
        };
        let key_type = cell_as_opt_string(row.get(1)).unwrap_or_else(|| "unknown".to_owned());
        let ttl = cell_as_i64(row.get(2)).unwrap_or(-1);
        let ttl_label = format_redis_ttl_label(ttl);
        tables.push(TableInfo {
            schema: db_name.to_owned(),
            name: key,
            estimated_rows: u64::try_from(ttl).ok(),
            columns: vec![
                ColumnInfo {
                    name: "type".to_owned(),
                    data_type: key_type,
                    nullable: false,
                    is_primary_key: false,
                    foreign_key: None,
                    default_expr: None,
                    ordinal_position: 1,
                },
                ColumnInfo {
                    name: "ttl".to_owned(),
                    data_type: ttl_label,
                    nullable: false,
                    is_primary_key: false,
                    foreign_key: None,
                    default_expr: None,
                    ordinal_position: 2,
                },
            ],
            primary_key: vec!["key".to_owned()],
            foreign_keys: Vec::new(),
        });
    }

    tables.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(SchemaInfo {
        name: db_name.to_owned(),
        tables,
        views: Vec::new(),
        indexes: Vec::new(),
        sequences: Vec::new(),
        functions: Vec::new(),
    })
}

async fn introspect_redis_key_columns(
    conn: &dyn DbConnection,
    db_name: &str,
    key: &str,
    cancel: &QueryCancelHandle,
) -> Result<(Vec<ColumnInfo>, Vec<String>, Vec<ForeignKeyInfo>), DbError> {
    let escaped = key.replace('"', "\\\"");
    let type_res = conn
        .execute(&format!("TYPE \"{escaped}\""), 1, Some(db_name), cancel)
        .await?;
    let ttl_res = conn
        .execute(&format!("TTL \"{escaped}\""), 1, Some(db_name), cancel)
        .await?;
    let key_type = type_res
        .rows
        .first()
        .and_then(|r| cell_as_opt_string(r.first()))
        .unwrap_or_else(|| "unknown".to_owned());
    let ttl = ttl_res
        .rows
        .first()
        .and_then(|r| cell_as_i64(r.first()))
        .unwrap_or(-1);
    let columns = vec![
        ColumnInfo {
            name: "type".to_owned(),
            data_type: key_type,
            nullable: false,
            is_primary_key: false,
            foreign_key: None,
            default_expr: None,
            ordinal_position: 1,
        },
        ColumnInfo {
            name: "ttl".to_owned(),
            data_type: format_redis_ttl_label(ttl),
            nullable: false,
            is_primary_key: false,
            foreign_key: None,
            default_expr: None,
            ordinal_position: 2,
        },
    ];
    Ok((columns, vec!["key".to_owned()], Vec::new()))
}

fn format_redis_ttl_label(ttl: i64) -> String {
    match ttl {
        -1 => "no-expiry".to_owned(),
        -2 => "missing".to_owned(),
        secs if secs >= 0 => format!("{secs}s"),
        other => format!("{other}s"),
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use super::{
        MYSQL_COLUMNS_SQL, MYSQL_FOREIGN_KEYS_SQL, MYSQL_INDEXES_SQL, MYSQL_LIST_SCHEMAS_SQL,
        MYSQL_ROUTINES_SQL, MYSQL_TABLES_SQL, MYSQL_VIEWS_SQL, PG_COLUMNS_SQL, PG_FOREIGN_KEYS_SQL,
        PG_FUNCTIONS_SQL, PG_INDEXES_SQL, PG_LIST_SCHEMAS_SQL, PG_PRIMARY_KEYS_SQL,
        PG_SEQUENCES_SQL, PG_TABLES_SQL, PG_VIEWS_SQL,
    };

    #[test]
    fn postgres_and_mysql_introspection_queries_are_parameterized() {
        for pg_sql in [
            PG_TABLES_SQL,
            PG_COLUMNS_SQL,
            PG_PRIMARY_KEYS_SQL,
            PG_FOREIGN_KEYS_SQL,
            PG_VIEWS_SQL,
            PG_INDEXES_SQL,
            PG_SEQUENCES_SQL,
            PG_FUNCTIONS_SQL,
        ] {
            assert!(pg_sql.contains("$1"), "PG query missing $1 param: {pg_sql}");
        }
        assert!(PG_LIST_SCHEMAS_SQL.contains("information_schema.schemata"));

        for mysql_sql in [
            MYSQL_TABLES_SQL,
            MYSQL_COLUMNS_SQL,
            MYSQL_FOREIGN_KEYS_SQL,
            MYSQL_VIEWS_SQL,
            MYSQL_INDEXES_SQL,
            MYSQL_ROUTINES_SQL,
        ] {
            assert!(
                mysql_sql.contains("= ?"),
                "MySQL query missing ? param: {mysql_sql}"
            );
        }
        assert!(MYSQL_LIST_SCHEMAS_SQL.contains("information_schema.SCHEMATA"));
    }
}
