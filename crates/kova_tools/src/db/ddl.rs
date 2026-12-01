//! Dialect-aware DDL generator for tables, views, indexes, sequences, and routines.

use std::fmt::Write as _;

use kova_config::DatabaseDialect;

use crate::db::error::DbError;
use crate::db::model::{
    DbObjectKind, FunctionInfo, FunctionKind, IndexInfo, SchemaCatalog, SchemaInfo, SequenceInfo,
    TableInfo, ViewInfo,
};

/// Generates a dialect-formatted DDL script for a named object in `catalog`.
///
/// # Errors
///
/// Returns [`DbError::Validation`] if the requested schema or object is not found.
pub fn generate_ddl_from_catalog(
    catalog: &SchemaCatalog,
    schema_name: &str,
    kind: DbObjectKind,
    object_name: &str,
) -> Result<String, DbError> {
    let schema = catalog
        .schemas
        .iter()
        .find(|s| s.name == schema_name)
        .ok_or_else(|| DbError::Validation(format!("schema `{schema_name}` not found")))?;
    generate_ddl(catalog.dialect, schema, kind, object_name)
}

/// Generates a dialect-formatted DDL script for a named object inside `schema`.
///
/// # Errors
///
/// Returns [`DbError::Validation`] if the requested object is not present in `schema`.
pub fn generate_ddl(
    dialect: DatabaseDialect,
    schema: &SchemaInfo,
    kind: DbObjectKind,
    object_name: &str,
) -> Result<String, DbError> {
    match kind {
        DbObjectKind::Table => {
            let table = schema
                .tables
                .iter()
                .find(|t| t.name == object_name)
                .ok_or_else(|| {
                    DbError::Validation(format!("table `{}.{object_name}` not found", schema.name))
                })?;
            Ok(render_table_ddl(dialect, table))
        }
        DbObjectKind::View => {
            let view = schema
                .views
                .iter()
                .find(|v| v.name == object_name)
                .ok_or_else(|| {
                    DbError::Validation(format!("view `{}.{object_name}` not found", schema.name))
                })?;
            Ok(render_view_ddl(dialect, view))
        }
        DbObjectKind::Index => {
            let index = schema
                .indexes
                .iter()
                .find(|i| i.name == object_name)
                .ok_or_else(|| {
                    DbError::Validation(format!("index `{}.{object_name}` not found", schema.name))
                })?;
            Ok(render_index_ddl(dialect, index))
        }
        DbObjectKind::Sequence => {
            let seq = schema
                .sequences
                .iter()
                .find(|s| s.name == object_name)
                .ok_or_else(|| {
                    DbError::Validation(format!(
                        "sequence `{}.{object_name}` not found",
                        schema.name
                    ))
                })?;
            Ok(render_sequence_ddl(dialect, seq))
        }
        DbObjectKind::Function | DbObjectKind::Procedure => {
            let func = schema
                .functions
                .iter()
                .find(|f| f.name == object_name)
                .ok_or_else(|| {
                    DbError::Validation(format!(
                        "routine `{}.{object_name}` not found",
                        schema.name
                    ))
                })?;
            Ok(render_function_ddl(dialect, func))
        }
    }
}

fn qualify_object(dialect: DatabaseDialect, schema: &str, name: &str) -> String {
    if dialect == DatabaseDialect::Sqlite && schema == "main" {
        return dialect.quote_ident(name);
    }
    format!(
        "{}.{}",
        dialect.quote_ident(schema),
        dialect.quote_ident(name)
    )
}

fn render_table_ddl(dialect: DatabaseDialect, table: &TableInfo) -> String {
    let mut lines = Vec::new();
    for col in &table.columns {
        let mut def = format!("    {} {}", dialect.quote_ident(&col.name), col.data_type);
        if !col.nullable {
            def.push_str(" NOT NULL");
        }
        if let Some(default_expr) = col.default_expr.as_deref().filter(|d| !d.is_empty()) {
            def.push_str(" DEFAULT ");
            def.push_str(default_expr);
        }
        lines.push(def);
    }

    if !table.primary_key.is_empty() {
        let pk_cols: Vec<String> = table
            .primary_key
            .iter()
            .map(|c| dialect.quote_ident(c))
            .collect();
        lines.push(format!("    PRIMARY KEY ({})", pk_cols.join(", ")));
    }

    for fk in &table.foreign_keys {
        let local_cols: Vec<String> = fk.columns.iter().map(|c| dialect.quote_ident(c)).collect();
        let target_cols: Vec<String> = fk
            .target_columns
            .iter()
            .map(|c| dialect.quote_ident(c))
            .collect();
        let target_qual = qualify_object(dialect, &fk.target_schema, &fk.target_table);
        let mut constraint = String::from("    ");
        if let Some(cname) = fk.constraint_name.as_deref().filter(|c| !c.is_empty()) {
            constraint.push_str("CONSTRAINT ");
            constraint.push_str(&dialect.quote_ident(cname));
            constraint.push(' ');
        }
        let _ = write!(
            constraint,
            "FOREIGN KEY ({}) REFERENCES {} ({})",
            local_cols.join(", "),
            target_qual,
            target_cols.join(", ")
        );
        if let Some(on_delete) = fk.on_delete.as_deref().filter(|s| !s.is_empty()) {
            constraint.push_str(" ON DELETE ");
            constraint.push_str(on_delete);
        }
        if let Some(on_update) = fk.on_update.as_deref().filter(|s| !s.is_empty()) {
            constraint.push_str(" ON UPDATE ");
            constraint.push_str(on_update);
        }
        lines.push(constraint);
    }

    let qual_table = qualify_object(dialect, &table.schema, &table.name);
    format!("CREATE TABLE {qual_table} (\n{}\n);", lines.join(",\n"))
}

fn render_view_ddl(dialect: DatabaseDialect, view: &ViewInfo) -> String {
    if let Some(def) = view
        .definition
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        let upper = def.to_ascii_uppercase();
        if upper.starts_with("CREATE ") {
            return ensure_trailing_semicolon(def);
        }
        let qual_view = qualify_object(dialect, &view.schema, &view.name);
        return ensure_trailing_semicolon(&format!("CREATE VIEW {qual_view} AS\n{def}"));
    }
    let qual_view = qualify_object(dialect, &view.schema, &view.name);
    format!("CREATE VIEW {qual_view} AS\nSELECT 1;")
}

fn render_index_ddl(dialect: DatabaseDialect, index: &IndexInfo) -> String {
    let unique = if index.is_unique { "UNIQUE " } else { "" };
    let qual_table = qualify_object(dialect, &index.schema, &index.table_name);
    let idx_ident = if dialect == DatabaseDialect::Postgres {
        dialect.quote_ident(&index.name)
    } else {
        qualify_object(dialect, &index.schema, &index.name)
    };
    let using_clause = match (dialect, index.method.as_deref()) {
        (DatabaseDialect::Postgres, Some(method)) if !method.is_empty() => {
            format!(" USING {method}")
        }
        _ => String::new(),
    };
    let cols: Vec<String> = index
        .columns
        .iter()
        .map(|c| {
            if c.contains('(') || c.contains(' ') {
                c.clone()
            } else {
                dialect.quote_ident(c)
            }
        })
        .collect();
    format!(
        "CREATE {unique}INDEX {idx_ident} ON {qual_table}{using_clause} ({});",
        cols.join(", ")
    )
}

fn render_sequence_ddl(dialect: DatabaseDialect, seq: &SequenceInfo) -> String {
    let qual_seq = qualify_object(dialect, &seq.schema, &seq.name);
    let mut parts = vec![format!("CREATE SEQUENCE {qual_seq}")];
    if !seq.data_type.is_empty() && dialect == DatabaseDialect::Postgres {
        parts.push(format!("AS {}", seq.data_type));
    }
    parts.push(format!("INCREMENT BY {}", seq.increment_by));
    if let Some(min) = seq.min_value {
        parts.push(format!("MINVALUE {min}"));
    }
    if let Some(max) = seq.max_value {
        parts.push(format!("MAXVALUE {max}"));
    }
    if let Some(start) = seq.start_value {
        parts.push(format!("START WITH {start}"));
    }
    format!("{};", parts.join("\n    "))
}

fn render_function_ddl(dialect: DatabaseDialect, func: &FunctionInfo) -> String {
    let qual_name = qualify_object(dialect, &func.schema, &func.name);
    let kind_kw = match func.kind {
        FunctionKind::Function => "FUNCTION",
        FunctionKind::Procedure => "PROCEDURE",
    };
    let mut out = format!("CREATE {kind_kw} {qual_name}({})", func.args_signature);
    if func.kind == FunctionKind::Function && !func.return_type.is_empty() {
        out.push_str(" RETURNS ");
        out.push_str(&func.return_type);
    }
    if let Some(lang) = func.language.as_deref().filter(|l| !l.is_empty()) {
        out.push_str("\nLANGUAGE ");
        out.push_str(lang);
    }
    out.push_str("\nAS $$\n-- routine body\n$$;");
    out
}

fn ensure_trailing_semicolon(sql: &str) -> String {
    let trimmed = sql.trim_end();
    if trimmed.ends_with(';') {
        trimmed.to_owned()
    } else {
        format!("{trimmed};")
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use kova_config::DatabaseDialect;

    use super::generate_ddl;
    use crate::db::model::{
        ColumnInfo, DbObjectKind, ForeignKeyInfo, FunctionInfo, FunctionKind, IndexInfo,
        SchemaInfo, SequenceInfo, TableInfo, ViewInfo,
    };

    fn sample_schema(schema_name: &str) -> SchemaInfo {
        SchemaInfo {
            name: schema_name.to_owned(),
            tables: vec![TableInfo {
                schema: schema_name.to_owned(),
                name: "orders".to_owned(),
                estimated_rows: Some(42),
                columns: vec![
                    ColumnInfo {
                        name: "id".to_owned(),
                        data_type: "bigint".to_owned(),
                        nullable: false,
                        is_primary_key: true,
                        foreign_key: None,
                        default_expr: None,
                        ordinal_position: 1,
                    },
                    ColumnInfo {
                        name: "user_id".to_owned(),
                        data_type: "bigint".to_owned(),
                        nullable: false,
                        is_primary_key: false,
                        foreign_key: None,
                        default_expr: None,
                        ordinal_position: 2,
                    },
                ],
                primary_key: vec!["id".to_owned()],
                foreign_keys: vec![ForeignKeyInfo {
                    constraint_name: Some("fk_orders_user".to_owned()),
                    columns: vec!["user_id".to_owned()],
                    target_schema: schema_name.to_owned(),
                    target_table: "users".to_owned(),
                    target_columns: vec!["id".to_owned()],
                    on_delete: Some("CASCADE".to_owned()),
                    on_update: None,
                }],
            }],
            views: vec![ViewInfo {
                schema: schema_name.to_owned(),
                name: "active_orders".to_owned(),
                definition: Some("SELECT id FROM orders".to_owned()),
                columns: Vec::new(),
            }],
            indexes: vec![IndexInfo {
                schema: schema_name.to_owned(),
                name: "idx_orders_user".to_owned(),
                table_name: "orders".to_owned(),
                is_unique: false,
                is_primary: false,
                method: Some("btree".to_owned()),
                columns: vec!["user_id".to_owned()],
            }],
            sequences: vec![SequenceInfo {
                schema: schema_name.to_owned(),
                name: "orders_id_seq".to_owned(),
                data_type: "bigint".to_owned(),
                increment_by: 1,
                min_value: Some(1),
                max_value: Some(9_223_372_036_854_775_807),
                start_value: Some(1),
            }],
            functions: vec![FunctionInfo {
                schema: schema_name.to_owned(),
                name: "calc_total".to_owned(),
                args_signature: "order_id bigint".to_owned(),
                return_type: "numeric".to_owned(),
                language: Some("sql".to_owned()),
                kind: FunctionKind::Function,
            }],
        }
    }

    #[test]
    fn generates_postgres_and_mysql_ddl_with_proper_quoting() {
        let pg_schema = sample_schema("public");
        let pg_table = generate_ddl(
            DatabaseDialect::Postgres,
            &pg_schema,
            DbObjectKind::Table,
            "orders",
        )
        .expect("pg table ddl");
        assert!(pg_table.contains("CREATE TABLE \"public\".\"orders\""));
        assert!(pg_table.contains("PRIMARY KEY (\"id\")"));
        assert!(pg_table.contains(
            "FOREIGN KEY (\"user_id\") REFERENCES \"public\".\"users\" (\"id\") ON DELETE CASCADE"
        ));

        let pg_idx = generate_ddl(
            DatabaseDialect::Postgres,
            &pg_schema,
            DbObjectKind::Index,
            "idx_orders_user",
        )
        .expect("pg index ddl");
        assert!(pg_idx.contains("USING btree (\"user_id\")"));

        let pg_seq = generate_ddl(
            DatabaseDialect::Postgres,
            &pg_schema,
            DbObjectKind::Sequence,
            "orders_id_seq",
        )
        .expect("pg seq ddl");
        assert!(pg_seq.contains("CREATE SEQUENCE \"public\".\"orders_id_seq\""));

        let pg_fn = generate_ddl(
            DatabaseDialect::Postgres,
            &pg_schema,
            DbObjectKind::Function,
            "calc_total",
        )
        .expect("pg fn ddl");
        assert!(pg_fn.contains(
            "CREATE FUNCTION \"public\".\"calc_total\"(order_id bigint) RETURNS numeric"
        ));

        let mysql_schema = sample_schema("shop");
        let mysql_table = generate_ddl(
            DatabaseDialect::MySql,
            &mysql_schema,
            DbObjectKind::Table,
            "orders",
        )
        .expect("mysql table ddl");
        assert!(mysql_table.contains("CREATE TABLE `shop`.`orders`"));
        assert!(mysql_table.contains("PRIMARY KEY (`id`)"));
        assert!(mysql_table.contains("REFERENCES `shop`.`users` (`id`)"));
    }
}
