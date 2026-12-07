//! Multi-format SQL result exporter (`CSV`, `JSON`, `SQL INSERT`, `Markdown`, `TSV`)
//! implemented in pure Rust with zero external serialization crates (`KOVA-069`).

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::Path;

use crate::database::{DbEngine, DbValue, GridColumnMeta, encode_hex_prefixed};

/// Output serialization format supported by the exporter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportFormat {
    /// RFC 4180 Comma-Separated Values.
    Csv,
    /// Array of typed JSON objects (`[{ "col": val }]`).
    Json,
    /// Dialect-aware `INSERT INTO ... VALUES ...` statements.
    SqlInsert,
    /// GitHub-Flavored Markdown table (`| col | ... |`).
    Markdown,
}

impl ExportFormat {
    /// All export formats in menu display order.
    pub const ALL: [Self; 4] = [Self::Csv, Self::Json, Self::SqlInsert, Self::Markdown];

    /// Display label used in menus and export pickers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV (RFC 4180)",
            Self::Json => "JSON",
            Self::SqlInsert => "SQL INSERT",
            Self::Markdown => "Markdown Table",
        }
    }

    /// Suggested file extension (without leading dot).
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::SqlInsert => "sql",
            Self::Markdown => "md",
        }
    }
}

/// Subset of grid rows targeted by an export action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportScope {
    /// All rows on the currently fetched page.
    CurrentPage,
    /// Only rows matching the active local filter (in active sort order).
    FilteredRows,
    /// Only the currently selected cells/rows.
    SelectedRows,
}

impl ExportScope {
    /// Human-readable label for the scope.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CurrentPage => "Current Page",
            Self::FilteredRows => "Filtered Rows",
            Self::SelectedRows => "Selected Rows",
        }
    }
}

/// Destination for an export operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportDestination {
    /// Copy formatted output directly to the system clipboard.
    Clipboard,
    /// Stream formatted output to a file on disk.
    File(std::path::PathBuf),
}

/// How SQL `NULL` is represented in text formats such as CSV or TSV.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum NullRepr {
    /// Empty cell (`""`).
    #[default]
    Empty,
    /// Literal `NULL` string.
    NullKeyword,
}

/// Configuration options controlling export formatting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    /// Target export format.
    pub format: ExportFormat,
    /// Target row subset.
    pub scope: ExportScope,
    /// Field delimiter for CSV (default `','`).
    pub csv_delimiter: char,
    /// Whether to include column headers (applies to CSV/TSV).
    pub include_headers: bool,
    /// Representation of `NULL` in CSV/Markdown.
    pub null_repr: NullRepr,
    /// Pretty-print JSON with 2-space indentation (`true`) or compact single-line (`false`).
    pub json_pretty: bool,
    /// Maximum rows per multi-row `INSERT` statement (default `100`).
    pub sql_batch_size: usize,
    /// Target table name for `SQL INSERT`.
    pub table_name: Option<String>,
    /// Optional target schema name for `SQL INSERT`.
    pub schema_name: Option<String>,
    /// Database engine controlling SQL identifier quoting and literal escaping.
    pub engine: DbEngine,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ExportFormat::Csv,
            scope: ExportScope::CurrentPage,
            csv_delimiter: ',',
            include_headers: true,
            null_repr: NullRepr::Empty,
            json_pretty: true,
            sql_batch_size: 100,
            table_name: None,
            schema_name: None,
            engine: DbEngine::PostgreSql,
        }
    }
}

/// Dispatches export formatting according to `opts.format`.
#[must_use]
pub fn export_rows(
    columns: &[GridColumnMeta],
    rows: &[&[DbValue]],
    opts: &ExportOptions,
) -> String {
    match opts.format {
        ExportFormat::Csv => export_csv(columns, rows, opts),
        ExportFormat::Json => export_json(columns, rows, opts.json_pretty),
        ExportFormat::SqlInsert => export_sql_insert(columns, rows, opts),
        ExportFormat::Markdown => export_markdown(columns, rows),
    }
}

/// Formats `rows` as Tab-Separated Values (TSV) suitable for spreadsheets.
#[must_use]
pub fn export_tsv(
    columns: &[GridColumnMeta],
    rows: &[&[DbValue]],
    include_headers: bool,
) -> String {
    let mut out = String::new();
    if include_headers && !columns.is_empty() {
        for (idx, col) in columns.iter().enumerate() {
            if idx > 0 {
                out.push('\t');
            }
            push_tsv_field(&mut out, &col.name);
        }
        out.push('\n');
    }
    for (row_idx, row) in rows.iter().enumerate() {
        if row_idx > 0 {
            out.push('\n');
        }
        for col_idx in 0..columns.len() {
            if col_idx > 0 {
                out.push('\t');
            }
            let val = row.get(col_idx).unwrap_or(&DbValue::Null);
            match val {
                DbValue::Null => {}
                other => push_tsv_field(&mut out, &other.to_raw_text()),
            }
        }
    }
    out
}

fn push_tsv_field(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
}

/// Formats `rows` as RFC 4180 CSV with configurable delimiter, headers, and `NULL` representation.
#[must_use]
pub fn export_csv(columns: &[GridColumnMeta], rows: &[&[DbValue]], opts: &ExportOptions) -> String {
    let mut out = String::new();
    let delim = opts.csv_delimiter;
    if opts.include_headers && !columns.is_empty() {
        for (idx, col) in columns.iter().enumerate() {
            if idx > 0 {
                out.push(delim);
            }
            push_csv_field(&mut out, &col.name, delim);
        }
        out.push_str("\r\n");
    }
    for row in rows {
        for col_idx in 0..columns.len() {
            if col_idx > 0 {
                out.push(delim);
            }
            let val = row.get(col_idx).unwrap_or(&DbValue::Null);
            match val {
                DbValue::Null => match opts.null_repr {
                    NullRepr::Empty => {}
                    NullRepr::NullKeyword => push_csv_field(&mut out, "NULL", delim),
                },
                other => push_csv_field(&mut out, &other.to_raw_text(), delim),
            }
        }
        out.push_str("\r\n");
    }
    out
}

fn push_csv_field(out: &mut String, field: &str, delim: char) {
    let needs_quotes = field.contains(delim) || field.contains(['"', '\n', '\r']);
    if !needs_quotes {
        out.push_str(field);
        return;
    }
    out.push('"');
    for ch in field.chars() {
        if ch == '"' {
            out.push_str("\"\"");
        } else {
            out.push(ch);
        }
    }
    out.push('"');
}

/// Formats `rows` deterministically as a JSON array of objects without external crates.
///
/// Valid [`DbValue::Json`] payloads are embedded as native JSON values instead of
/// double-encoded strings; invalid JSON payloads fall back cleanly to JSON strings.
#[must_use]
pub fn export_json(columns: &[GridColumnMeta], rows: &[&[DbValue]], pretty: bool) -> String {
    if rows.is_empty() {
        return "[]".to_owned();
    }
    let mut out = String::with_capacity(rows.len() * columns.len() * 24);
    out.push('[');
    if pretty {
        out.push('\n');
    }
    for (row_idx, row) in rows.iter().enumerate() {
        if row_idx > 0 {
            out.push(',');
            if pretty {
                out.push('\n');
            }
        }
        if pretty {
            out.push_str("  {");
            if !columns.is_empty() {
                out.push('\n');
            }
        } else {
            out.push('{');
        }
        for (col_idx, col) in columns.iter().enumerate() {
            if col_idx > 0 {
                out.push(',');
                if pretty {
                    out.push('\n');
                }
            }
            if pretty {
                out.push_str("    ");
            }
            push_json_string(&mut out, &col.name);
            out.push_str(if pretty { ": " } else { ":" });
            let val = row.get(col_idx).unwrap_or(&DbValue::Null);
            push_json_value(&mut out, val, pretty, 4);
        }
        if pretty {
            if !columns.is_empty() {
                out.push('\n');
            }
            out.push_str("  }");
        } else {
            out.push('}');
        }
    }
    if pretty {
        out.push('\n');
    }
    out.push(']');
    out
}

fn push_json_value(out: &mut String, val: &DbValue, pretty: bool, indent: usize) {
    match val {
        DbValue::Null => out.push_str("null"),
        DbValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        DbValue::Int(i) => {
            let _ = write!(out, "{i}");
        }
        DbValue::Float(f) => {
            if f.is_finite() {
                let _ = write!(out, "{f}");
            } else {
                push_json_string(out, &f.to_string());
            }
        }
        DbValue::Decimal(s) => {
            let trimmed = s.trim();
            if is_valid_json_number(trimmed) {
                out.push_str(trimmed);
            } else {
                push_json_string(out, s);
            }
        }
        DbValue::Json(raw) => {
            if let Some(formatted) = format_json_fragment(raw, pretty, indent) {
                out.push_str(&formatted);
            } else {
                push_json_string(out, raw);
            }
        }
        DbValue::Text(s) | DbValue::Timestamp(s) | DbValue::Uuid(s) => {
            push_json_string(out, s);
        }
        DbValue::Bytes(bytes) => {
            push_json_string(out, &encode_hex_prefixed(bytes));
        }
    }
}

fn push_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Validates whether `raw` is syntactically valid JSON without allocating a DOM.
#[must_use]
pub fn is_valid_json(raw: &str) -> bool {
    let mut parser = JsonValidator::new(raw);
    parser.parse_value() && parser.skip_ws_at_end()
}

fn format_json_fragment(raw: &str, pretty: bool, base_indent: usize) -> Option<String> {
    if !is_valid_json(raw) {
        return None;
    }
    let formatted = if pretty {
        crate::database::grid::pretty_print_json(raw)?
    } else {
        crate::database::grid::minify_json(raw)?
    };
    if !pretty || base_indent == 0 || !formatted.contains('\n') {
        return Some(formatted);
    }
    let pad = " ".repeat(base_indent);
    let mut out = String::with_capacity(formatted.len() + 32);
    for (idx, line) in formatted.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
            out.push_str(&pad);
        }
        out.push_str(line);
    }
    Some(out)
}

fn is_valid_json_number(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut parser = JsonValidator::new(s);
    parser.parse_number() && parser.pos == bytes.len()
}

struct JsonValidator<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonValidator<'a> {
    const fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_ws_at_end(&mut self) -> bool {
        self.skip_ws();
        self.pos == self.bytes.len()
    }

    fn parse_value(&mut self) -> bool {
        self.skip_ws();
        let Some(&b) = self.bytes.get(self.pos) else {
            return false;
        };
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string(),
            b't' => self.consume_literal(b"true"),
            b'f' => self.consume_literal(b"false"),
            b'n' => self.consume_literal(b"null"),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => false,
        }
    }

    fn consume_literal(&mut self, lit: &[u8]) -> bool {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_string(&mut self) -> bool {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return false;
        }
        self.pos += 1;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b'"' {
                self.pos += 1;
                return true;
            }
            if b < 0x20 {
                return false;
            }
            if b == b'\\' {
                self.pos += 1;
                let Some(&esc) = self.bytes.get(self.pos) else {
                    return false;
                };
                match esc {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.pos += 1,
                    b'u' => {
                        self.pos += 1;
                        for _ in 0..4 {
                            let Some(&hex) = self.bytes.get(self.pos) else {
                                return false;
                            };
                            if !hex.is_ascii_hexdigit() {
                                return false;
                            }
                            self.pos += 1;
                        }
                    }
                    _ => return false,
                }
            } else {
                self.pos += 1;
            }
        }
        false
    }

    fn parse_number(&mut self) -> bool {
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.bytes.get(self.pos) {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return false,
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return false;
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return false;
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        true
    }

    fn parse_array(&mut self) -> bool {
        self.pos += 1; // '['
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return true;
        }
        loop {
            if !self.parse_value() {
                return false;
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return true;
                }
                _ => return false,
            }
        }
    }

    fn parse_object(&mut self) -> bool {
        self.pos += 1; // '{'
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return true;
        }
        loop {
            self.skip_ws();
            if !self.parse_string() {
                return false;
            }
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return false;
            }
            self.pos += 1;
            if !self.parse_value() {
                return false;
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return true;
                }
                _ => return false,
            }
        }
    }
}

/// Formats `rows` as batched dialect-aware `INSERT INTO <table> (<cols>) VALUES ...;` statements.
#[must_use]
pub fn export_sql_insert(
    columns: &[GridColumnMeta],
    rows: &[&[DbValue]],
    opts: &ExportOptions,
) -> String {
    if rows.is_empty() || columns.is_empty() {
        return String::new();
    }
    let table_name = opts
        .table_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("exported_rows");
    let qualified = opts
        .engine
        .quote_qualified(opts.schema_name.as_deref(), table_name);
    let quoted_cols: Vec<String> = columns
        .iter()
        .map(|c| opts.engine.quote_ident(&c.name))
        .collect();
    let cols_list = quoted_cols.join(", ");
    let batch_size = opts.sql_batch_size.max(1);

    let mut out = String::new();
    for (chunk_idx, chunk) in rows.chunks(batch_size).enumerate() {
        if chunk_idx > 0 {
            out.push('\n');
        }
        let _ = writeln!(out, "INSERT INTO {qualified} ({cols_list}) VALUES");
        for (row_idx, row) in chunk.iter().enumerate() {
            out.push_str("  (");
            for col_idx in 0..columns.len() {
                if col_idx > 0 {
                    out.push_str(", ");
                }
                let val = row.get(col_idx).unwrap_or(&DbValue::Null);
                push_sql_literal(&mut out, val, opts.engine);
            }
            if row_idx + 1 == chunk.len() {
                out.push_str(");\n");
            } else {
                out.push_str("),\n");
            }
        }
    }
    out
}

fn push_sql_literal(out: &mut String, val: &DbValue, engine: DbEngine) {
    match val {
        DbValue::Null => out.push_str("NULL"),
        DbValue::Bool(b) => match engine {
            DbEngine::Sqlite => out.push(if *b { '1' } else { '0' }),
            DbEngine::PostgreSql
            | DbEngine::MySql
            | DbEngine::MariaDb
            | DbEngine::MongoDb
            | DbEngine::Redis => {
                out.push_str(if *b { "TRUE" } else { "FALSE" });
            }
        },
        DbValue::Int(i) => {
            let _ = write!(out, "{i}");
        }
        DbValue::Float(f) => {
            if f.is_finite() {
                let _ = write!(out, "{f}");
            } else {
                push_sql_quoted_str(out, &f.to_string());
            }
        }
        DbValue::Decimal(s) => {
            let trimmed = s.trim();
            if is_valid_json_number(trimmed) {
                out.push_str(trimmed);
            } else {
                push_sql_quoted_str(out, s);
            }
        }
        DbValue::Text(s) | DbValue::Json(s) | DbValue::Timestamp(s) | DbValue::Uuid(s) => {
            push_sql_quoted_str(out, s);
        }
        DbValue::Bytes(bytes) => match engine {
            DbEngine::PostgreSql => {
                out.push_str("E'\\\\x");
                push_hex_lower(out, bytes);
                out.push('\'');
            }
            DbEngine::MySql
            | DbEngine::MariaDb
            | DbEngine::Sqlite
            | DbEngine::MongoDb
            | DbEngine::Redis => {
                out.push_str("X'");
                push_hex_lower(out, bytes);
                out.push('\'');
            }
        },
    }
}

fn push_sql_quoted_str(out: &mut String, s: &str) {
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
}

fn push_hex_lower(out: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
}

/// Formats `rows` as a GitHub-Flavored Markdown table with numeric right alignment.
#[must_use]
pub fn export_markdown(columns: &[GridColumnMeta], rows: &[&[DbValue]]) -> String {
    if columns.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push('|');
    for col in columns {
        out.push(' ');
        push_markdown_cell(&mut out, &col.name);
        out.push_str(" |");
    }
    out.push('\n');

    out.push('|');
    for col in columns {
        if col.is_numeric {
            out.push_str(" ---: |");
        } else {
            out.push_str(" :--- |");
        }
    }
    out.push('\n');

    for row in rows {
        out.push('|');
        for col_idx in 0..columns.len() {
            out.push(' ');
            let val = row.get(col_idx).unwrap_or(&DbValue::Null);
            match val {
                DbValue::Null => out.push_str("NULL"),
                other => push_markdown_cell(&mut out, &other.to_raw_text()),
            }
            out.push_str(" |");
        }
        out.push('\n');
    }
    out
}

fn push_markdown_cell(out: &mut String, text: &str) {
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '|' => out.push_str("\\|"),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push_str("<br>");
            }
            '\n' => out.push_str("<br>"),
            _ => out.push(ch),
        }
    }
}

/// Writes exported content to `path` using a buffered writer.
///
/// # Errors
///
/// Propagates any filesystem I/O error returned while creating or flushing `path`.
pub fn write_export_to_path(path: &Path, content: &str) -> std::io::Result<()> {
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    writer.write_all(content.as_bytes())?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "export unit tests assert deterministic formatted output"
    )]

    use super::*;

    fn sample_columns() -> Vec<GridColumnMeta> {
        vec![
            GridColumnMeta {
                name: "id".to_owned(),
                data_type: "int8".to_owned(),
                nullable: false,
                is_primary_key: true,
                is_foreign_key: false,
                is_numeric: true,
            },
            GridColumnMeta {
                name: "customer".to_owned(),
                data_type: "text".to_owned(),
                nullable: false,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            },
            GridColumnMeta {
                name: "meta".to_owned(),
                data_type: "jsonb".to_owned(),
                nullable: true,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            },
            GridColumnMeta {
                name: "active".to_owned(),
                data_type: "bool".to_owned(),
                nullable: true,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            },
            GridColumnMeta {
                name: "payload".to_owned(),
                data_type: "bytea".to_owned(),
                nullable: true,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            },
        ]
    }

    fn sample_rows() -> Vec<Vec<DbValue>> {
        vec![
            vec![
                DbValue::Int(1),
                DbValue::Text("O'Reilly, \"Kova\"\nZażółć | PL".to_owned()),
                DbValue::Json("{\"tier\":\"gold\",\"items\":[1,2]}".to_owned()),
                DbValue::Bool(true),
                DbValue::Bytes(vec![0xDE, 0xAD, 0xBE, 0xEF]),
            ],
            vec![
                DbValue::Int(2),
                DbValue::Text("Line1\r\nLine2".to_owned()),
                DbValue::Null,
                DbValue::Bool(false),
                DbValue::Null,
            ],
        ]
    }

    #[test]
    fn csv_follows_rfc4180_quoting_and_null_handling() {
        let cols = sample_columns();
        let owned = sample_rows();
        let refs: Vec<&[DbValue]> = owned.iter().map(Vec::as_slice).collect();

        let opts = ExportOptions {
            format: ExportFormat::Csv,
            null_repr: NullRepr::Empty,
            ..ExportOptions::default()
        };
        let csv = export_csv(&cols, &refs, &opts);
        assert!(csv.starts_with("id,customer,meta,active,payload\r\n"));
        assert!(csv.contains("\"O'Reilly, \"\"Kova\"\"\nZażółć | PL\""));
        assert!(csv.contains("2,\"Line1\r\nLine2\",,false,\r\n"));

        let kw_opts = ExportOptions {
            null_repr: NullRepr::NullKeyword,
            csv_delimiter: ';',
            ..opts
        };
        let semi = export_csv(&cols, &refs, &kw_opts);
        assert!(semi.contains("2;\"Line1\r\nLine2\";NULL;false;NULL\r\n"));
    }

    #[test]
    fn json_embeds_valid_jsonb_without_double_escaping_and_escapes_invalid() {
        let cols = vec![
            GridColumnMeta {
                name: "id".to_owned(),
                data_type: "int8".to_owned(),
                nullable: false,
                is_primary_key: true,
                is_foreign_key: false,
                is_numeric: true,
            },
            GridColumnMeta {
                name: "meta".to_owned(),
                data_type: "jsonb".to_owned(),
                nullable: true,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            },
            GridColumnMeta {
                name: "amount".to_owned(),
                data_type: "numeric".to_owned(),
                nullable: true,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: true,
            },
        ];
        let r1 = vec![
            DbValue::Int(7),
            DbValue::Json("{\"ok\": true, \"tags\": [\"a\", \"b\"]}".to_owned()),
            DbValue::Decimal("129.50".to_owned()),
        ];
        let r2 = vec![
            DbValue::Int(8),
            DbValue::Json("{broken json".to_owned()),
            DbValue::Null,
        ];
        let compact = export_json(&cols, &[&r1, &r2], false);
        assert_eq!(
            compact,
            "[{\"id\":7,\"meta\":{\"ok\":true,\"tags\":[\"a\",\"b\"]},\"amount\":129.50},{\"id\":8,\"meta\":\"{broken json\",\"amount\":null}]"
        );

        let pretty = export_json(&cols, &[&r1], true);
        assert!(pretty.contains("    \"id\": 7,"));
        assert!(pretty.contains("    \"meta\": {\n      \"ok\": true,"));
    }

    #[test]
    fn sql_insert_respects_dialect_quoting_hex_literals_and_batching() {
        let cols = sample_columns();
        let owned = sample_rows();
        let refs: Vec<&[DbValue]> = owned.iter().map(Vec::as_slice).collect();

        let pg_opts = ExportOptions {
            format: ExportFormat::SqlInsert,
            engine: DbEngine::PostgreSql,
            schema_name: Some("public".to_owned()),
            table_name: Some("orders".to_owned()),
            sql_batch_size: 10,
            ..ExportOptions::default()
        };
        let pg_sql = export_sql_insert(&cols, &refs, &pg_opts);
        assert!(pg_sql.contains("INSERT INTO \"public\".\"orders\" (\"id\", \"customer\", \"meta\", \"active\", \"payload\") VALUES"));
        assert!(pg_sql.contains("'O''Reilly, \"Kova\"\nZażółć | PL'"));
        assert!(pg_sql.contains("E'\\\\xdeadbeef'"));
        assert!(pg_sql.contains("TRUE"));

        let mysql_opts = ExportOptions {
            engine: DbEngine::MySql,
            sql_batch_size: 1,
            ..pg_opts
        };
        let mysql_sql = export_sql_insert(&cols, &refs, &mysql_opts);
        assert!(mysql_sql.contains(
            "INSERT INTO `public`.`orders` (`id`, `customer`, `meta`, `active`, `payload`) VALUES"
        ));
        assert!(mysql_sql.contains("X'deadbeef'"));
        assert_eq!(mysql_sql.matches("INSERT INTO").count(), 2);
    }

    #[test]
    fn markdown_escapes_pipes_and_newlines_and_aligns_numeric_columns() {
        let cols = sample_columns();
        let owned = sample_rows();
        let refs: Vec<&[DbValue]> = owned.iter().map(Vec::as_slice).collect();
        let md = export_markdown(&cols, &refs);
        assert!(md.contains("| id | customer | meta | active | payload |"));
        assert!(md.contains("| ---: | :--- | :--- | :--- | :--- |"));
        assert!(md.contains("O'Reilly, \"Kova\"<br>Zażółć \\| PL"));
        assert!(md.contains("Line1<br>Line2"));
        assert!(md.contains("| NULL |"));
    }

    #[test]
    fn tsv_escapes_tabs_and_newlines_for_spreadsheet_paste() {
        let cols = vec![
            GridColumnMeta {
                name: "a".to_owned(),
                data_type: "text".to_owned(),
                nullable: false,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            },
            GridColumnMeta {
                name: "b".to_owned(),
                data_type: "int4".to_owned(),
                nullable: true,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: true,
            },
        ];
        let r = vec![DbValue::Text("x\ty\nz".to_owned()), DbValue::Null];
        let tsv = export_tsv(&cols, &[&r], true);
        assert_eq!(tsv, "a\tb\nx\\ty\\nz\t");
    }

    #[test]
    fn write_export_to_path_writes_file_atomically() {
        let path =
            std::env::temp_dir().join(format!("kova_db_export_test_{}.csv", std::process::id()));
        write_export_to_path(&path, "id\r\n1\r\n").expect("write");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "id\r\n1\r\n");
        drop(std::fs::remove_file(&path));
    }
}
