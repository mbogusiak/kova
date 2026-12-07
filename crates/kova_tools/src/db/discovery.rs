//! Non-secret project database auto-discovery from `docker-compose` and Spring `application` YAML (`KOVA-107`).
//!
//! Reads only non-secret connection metadata (dialect, host, port, database, username,
//! SQLite path) and strictly ignores passwords, tokens, secret references, URL userinfo
//! passwords, and secret query parameters. Error messages never echo raw YAML line text
//! so malformed lines near credentials cannot leak secrets.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use kova_config::{
    ConnectionProfile, ConnectionScope, DatabaseDialect, EnvironmentTag, PasswordStorage,
    PoolConfig, SshTunnelConfig, SslConfig,
};

use crate::db::error::DbError;

/// A password-free database profile discovered from a project configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredProfile {
    /// Path relative to the project root where the profile was discovered.
    pub source_file: PathBuf,
    /// Docker Compose service name or Spring profile / datasource name.
    pub service: String,
    /// Validated, project-scoped, password-free connection profile.
    pub profile: ConnectionProfile,
}

/// Discovers non-secret database connection profiles under `root`, deriving a stable
/// project scope identifier from the root directory name.
///
/// Scans `docker-compose.yml`/`docker-compose.yaml`/`compose.yml`/`compose.yaml` and
/// Spring `application*.yml`/`application*.yaml` (at root and `src/main/resources/`).
///
/// # Errors
///
/// Returns [`DbError::Validation`] if a discovered YAML file is malformed (without
/// including raw line contents) or if `root` is unreadable.
pub fn discover_project_databases(root: &Path) -> Result<Vec<DiscoveredProfile>, DbError> {
    let project_id = derive_project_id(root);
    discover_project_databases_for_project(root, &project_id)
}

/// Discovers non-secret database connection profiles under `root`, scoping every
/// discovered [`ConnectionProfile`] to `ConnectionScope::Project { project_id }`.
///
/// # Errors
///
/// Returns [`DbError::Validation`] if `project_id` is invalid, a candidate YAML file
/// cannot be read, or a YAML file is syntactically malformed.
pub fn discover_project_databases_for_project(
    root: &Path,
    project_id: &str,
) -> Result<Vec<DiscoveredProfile>, DbError> {
    validate_project_id(project_id)?;
    if !root.exists() {
        return Ok(Vec::new());
    }

    let mut discovered = Vec::new();
    let mut seen_ids = HashSet::new();

    for rel in collect_compose_files(root) {
        let full = root.join(&rel);
        let content = std::fs::read_to_string(&full).map_err(|_| {
            DbError::Validation(format!("failed to read compose file `{}`", rel.display()))
        })?;
        let docs = parse_yaml_documents(&content, &rel)?;
        for doc in &docs {
            extract_compose_profiles(doc, &rel, project_id, &mut seen_ids, &mut discovered);
        }
    }

    for rel in collect_spring_files(root) {
        let full = root.join(&rel);
        let content = std::fs::read_to_string(&full).map_err(|_| {
            DbError::Validation(format!("failed to read Spring config `{}`", rel.display()))
        })?;
        let docs = parse_yaml_documents(&content, &rel)?;
        for (doc_idx, doc) in docs.iter().enumerate() {
            extract_spring_profiles(
                doc,
                doc_idx,
                &rel,
                project_id,
                &mut seen_ids,
                &mut discovered,
            );
        }
    }

    Ok(discovered)
}

fn derive_project_id(root: &Path) -> String {
    let raw = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project");
    let slug = sanitize_slug(raw);
    if slug.is_empty() {
        "project".to_owned()
    } else {
        slug
    }
}

fn validate_project_id(project_id: &str) -> Result<(), DbError> {
    if project_id.is_empty()
        || project_id == "."
        || project_id == ".."
        || project_id.contains(['/', '\\', '\0'])
        || project_id.contains("..")
        || project_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(DbError::Validation(
            "invalid project_id for database discovery".to_owned(),
        ));
    }
    Ok(())
}

fn collect_compose_files(root: &Path) -> Vec<PathBuf> {
    const CANDIDATES: [&str; 4] = [
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yml",
        "compose.yaml",
    ];
    CANDIDATES
        .iter()
        .map(PathBuf::from)
        .filter(|rel| root.join(rel).is_file())
        .collect()
}

fn collect_spring_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for dir_rel in [PathBuf::new(), PathBuf::from("src/main/resources")] {
        let dir = if dir_rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&dir_rel)
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_file() {
                    return None;
                }
                let name = entry.file_name().to_str()?.to_owned();
                if is_spring_application_yaml(&name) {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        names.sort();
        for name in names {
            let rel = if dir_rel.as_os_str().is_empty() {
                PathBuf::from(name)
            } else {
                dir_rel.join(name)
            };
            found.push(rel);
        }
    }
    found
}

fn is_spring_application_yaml(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".yml")
        .or_else(|| lower.strip_suffix(".yaml"));
    let Some(stem) = stem else {
        return false;
    };
    stem == "application" || stem.starts_with("application-")
}

// ---------------------------------------------------------------------------
// Minimal, safe YAML subset parser (indented mappings, sequences, scalars)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum YamlNode {
    Scalar(String),
    Map(BTreeMap<String, Self>),
    Seq(Vec<Self>),
}

impl YamlNode {
    fn as_map(&self) -> Option<&BTreeMap<String, Self>> {
        match self {
            Self::Map(m) => Some(m),
            _ => None,
        }
    }

    fn as_seq(&self) -> Option<&[Self]> {
        match self {
            Self::Seq(s) => Some(s),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Scalar(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn get_path(&self, path: &[&str]) -> Option<&Self> {
        let mut current = self;
        for &segment in path {
            current = current.as_map()?.get(segment)?;
        }
        Some(current)
    }
}

#[derive(Debug)]
struct YamlLine<'a> {
    line_no: usize,
    indent: usize,
    text: &'a str,
}

fn parse_yaml_documents(input: &str, rel_path: &Path) -> Result<Vec<YamlNode>, DbError> {
    let mut raw_docs: Vec<Vec<YamlLine<'_>>> = vec![Vec::new()];

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let without_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if without_cr.trim().is_empty() || without_cr.trim_start().starts_with('#') {
            continue;
        }
        let trimmed = without_cr.trim();
        if trimmed == "---" || trimmed.starts_with("--- ") {
            if !raw_docs.last().is_none_or(Vec::is_empty) {
                raw_docs.push(Vec::new());
            }
            continue;
        }
        if trimmed == "..." {
            continue;
        }

        let indent = count_leading_spaces(without_cr, rel_path, line_no)?;
        let content = &without_cr[indent..];
        let stripped = strip_unquoted_comment(content, rel_path, line_no)?;
        if stripped.is_empty() {
            continue;
        }
        if let Some(current_doc) = raw_docs.last_mut() {
            current_doc.push(YamlLine {
                line_no,
                indent,
                text: stripped,
            });
        }
    }

    let mut docs = Vec::new();
    for lines in raw_docs {
        if lines.is_empty() {
            continue;
        }
        let mut cursor = 0usize;
        let base_indent = lines[0].indent;
        let node = parse_block(&lines, &mut cursor, base_indent, rel_path)?;
        if cursor < lines.len() {
            return Err(yaml_syntax_error(rel_path, lines[cursor].line_no));
        }
        docs.push(node);
    }
    Ok(docs)
}

fn count_leading_spaces(line: &str, rel_path: &Path, line_no: usize) -> Result<usize, DbError> {
    let mut count = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => count += 1,
            b'\t' => return Err(yaml_syntax_error(rel_path, line_no)),
            _ => break,
        }
    }
    Ok(count)
}

fn strip_unquoted_comment<'a>(
    text: &'a str,
    rel_path: &Path,
    line_no: usize,
) -> Result<&'a str, DbError> {
    let bytes = text.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    return Ok(text[..i].trim_end());
                }
                _ => {}
            }
        }
        i += 1;
    }

    if in_single || in_double {
        return Err(yaml_syntax_error(rel_path, line_no));
    }
    Ok(text.trim_end())
}

fn parse_block(
    lines: &[YamlLine<'_>],
    cursor: &mut usize,
    expected_indent: usize,
    rel_path: &Path,
) -> Result<YamlNode, DbError> {
    if *cursor >= lines.len() {
        return Ok(YamlNode::Map(BTreeMap::new()));
    }
    if is_sequence_item(lines[*cursor].text) {
        parse_sequence(lines, cursor, expected_indent, rel_path)
    } else {
        parse_mapping(lines, cursor, expected_indent, rel_path)
    }
}

fn is_sequence_item(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

fn parse_sequence(
    lines: &[YamlLine<'_>],
    cursor: &mut usize,
    expected_indent: usize,
    rel_path: &Path,
) -> Result<YamlNode, DbError> {
    let mut items = Vec::new();
    while *cursor < lines.len() {
        let line = &lines[*cursor];
        if line.indent < expected_indent {
            break;
        }
        if line.indent > expected_indent {
            return Err(yaml_syntax_error(rel_path, line.line_no));
        }
        if !is_sequence_item(line.text) {
            break;
        }
        let rest = line.text.strip_prefix('-').unwrap_or("").trim();
        *cursor += 1;

        if rest.is_empty() {
            if *cursor < lines.len() && lines[*cursor].indent > expected_indent {
                let child_indent = lines[*cursor].indent;
                items.push(parse_block(lines, cursor, child_indent, rel_path)?);
            } else {
                items.push(YamlNode::Scalar(String::new()));
            }
        } else {
            items.push(YamlNode::Scalar(unquote_scalar(
                rest,
                rel_path,
                line.line_no,
            )?));
        }
    }
    Ok(YamlNode::Seq(items))
}

fn parse_mapping(
    lines: &[YamlLine<'_>],
    cursor: &mut usize,
    expected_indent: usize,
    rel_path: &Path,
) -> Result<YamlNode, DbError> {
    let mut map = BTreeMap::new();
    while *cursor < lines.len() {
        let line = &lines[*cursor];
        if line.indent < expected_indent {
            break;
        }
        if line.indent > expected_indent {
            return Err(yaml_syntax_error(rel_path, line.line_no));
        }
        if is_sequence_item(line.text) {
            break;
        }

        let (raw_key, raw_val) =
            split_key_value(line.text).ok_or_else(|| yaml_syntax_error(rel_path, line.line_no))?;
        let key = unquote_scalar(raw_key, rel_path, line.line_no)?;
        let line_no = line.line_no;
        *cursor += 1;

        let value = if raw_val.is_empty() {
            if *cursor < lines.len() && lines[*cursor].indent > expected_indent {
                let child_indent = lines[*cursor].indent;
                parse_block(lines, cursor, child_indent, rel_path)?
            } else {
                YamlNode::Scalar(String::new())
            }
        } else if raw_val.starts_with('[') || raw_val.starts_with('{') {
            parse_inline_flow(raw_val, rel_path, line_no)?
        } else {
            YamlNode::Scalar(unquote_scalar(raw_val, rel_path, line_no)?)
        };

        // Never retain secret-named keys in the parsed AST at all.
        if !is_secret_key_name(&key) {
            insert_dotted_key(&mut map, &key, value);
        }
    }
    Ok(YamlNode::Map(map))
}

fn insert_dotted_key(map: &mut BTreeMap<String, YamlNode>, key: &str, value: YamlNode) {
    if !key.contains('.') {
        map.insert(key.to_owned(), value);
        return;
    }
    let parts: Vec<&str> = key.split('.').collect();
    if parts.iter().any(|p| p.is_empty() || is_secret_key_name(p)) {
        return;
    }
    let mut current = map;
    for segment in &parts[..parts.len() - 1] {
        let entry = current
            .entry((*segment).to_owned())
            .or_insert_with(|| YamlNode::Map(BTreeMap::new()));
        let YamlNode::Map(sub) = entry else {
            return;
        };
        current = sub;
    }
    if let Some(last) = parts.last() {
        current.insert((*last).to_owned(), value);
    }
}

fn parse_inline_flow(raw: &str, rel_path: &Path, line_no: usize) -> Result<YamlNode, DbError> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let mut seq = Vec::new();
        for part in inner.split(',') {
            let item = part.trim();
            if !item.is_empty() {
                seq.push(YamlNode::Scalar(unquote_scalar(item, rel_path, line_no)?));
            }
        }
        return Ok(YamlNode::Seq(seq));
    }
    if let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let mut map = BTreeMap::new();
        for part in inner.split(',') {
            let item = part.trim();
            if item.is_empty() {
                continue;
            }
            let (k, v) =
                split_key_value(item).ok_or_else(|| yaml_syntax_error(rel_path, line_no))?;
            let key = unquote_scalar(k, rel_path, line_no)?;
            if !is_secret_key_name(&key) {
                let val = unquote_scalar(v, rel_path, line_no)?;
                map.insert(key, YamlNode::Scalar(val));
            }
        }
        return Ok(YamlNode::Map(map));
    }
    Err(yaml_syntax_error(rel_path, line_no))
}

fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b':' if !in_single && !in_double => {
                let at_end = i + 1 == bytes.len();
                let followed_by_space = !at_end && bytes[i + 1].is_ascii_whitespace();
                if at_end || followed_by_space {
                    let key = line[..i].trim();
                    let val = if at_end { "" } else { line[i + 1..].trim() };
                    if key.is_empty() {
                        return None;
                    }
                    return Some((key, val));
                }
            }
            _ => {}
        }
    }
    None
}

fn unquote_scalar(raw: &str, rel_path: &Path, line_no: usize) -> Result<String, DbError> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('\'') {
        let Some(inner) = rest.strip_suffix('\'') else {
            return Err(yaml_syntax_error(rel_path, line_no));
        };
        return Ok(inner.replace("''", "'"));
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let Some(inner) = rest.strip_suffix('"') else {
            return Err(yaml_syntax_error(rel_path, line_no));
        };
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => out.push(other),
                    None => return Err(yaml_syntax_error(rel_path, line_no)),
                }
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    Ok(trimmed.to_owned())
}

fn yaml_syntax_error(rel_path: &Path, line_no: usize) -> DbError {
    // Never echo raw YAML line content so secrets near syntax errors cannot leak.
    DbError::Validation(format!(
        "malformed YAML in `{}` at line {line_no}",
        rel_path.display()
    ))
}

// ---------------------------------------------------------------------------
// Docker Compose extraction
// ---------------------------------------------------------------------------

fn extract_compose_profiles(
    doc: &YamlNode,
    rel_path: &Path,
    project_id: &str,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<DiscoveredProfile>,
) {
    let Some(services) = doc.get_path(&["services"]).and_then(YamlNode::as_map) else {
        return;
    };

    for (service_name, service_node) in services {
        let Some(service_map) = service_node.as_map() else {
            continue;
        };
        let Some(image) = service_map.get("image").and_then(YamlNode::as_str) else {
            continue;
        };
        let Some(dialect) = dialect_from_docker_image(image) else {
            continue;
        };

        let env = extract_safe_compose_env(service_map.get("environment"));
        let port = service_map
            .get("ports")
            .and_then(|p| extract_compose_host_port(p, dialect))
            .or_else(|| dialect.default_port());

        let (database, username) = match dialect {
            DatabaseDialect::Postgres => (
                env.get("POSTGRES_DB").cloned(),
                env.get("POSTGRES_USER").cloned(),
            ),
            DatabaseDialect::MySql => (
                env.get("MYSQL_DATABASE").cloned(),
                env.get("MYSQL_USER").cloned(),
            ),
            DatabaseDialect::MariaDb => (
                env.get("MARIADB_DATABASE")
                    .or_else(|| env.get("MYSQL_DATABASE"))
                    .cloned(),
                env.get("MARIADB_USER")
                    .or_else(|| env.get("MYSQL_USER"))
                    .cloned(),
            ),
            DatabaseDialect::MongoDb => (
                env.get("MONGO_INITDB_DATABASE").cloned(),
                env.get("MONGO_INITDB_ROOT_USERNAME").cloned(),
            ),
            DatabaseDialect::Redis | DatabaseDialect::Sqlite => (None, None),
        };

        let id = unique_profile_id(seen_ids, "compose", service_name);
        let profile = ConnectionProfile {
            id,
            name: format!("{service_name} (Docker Compose)"),
            dialect,
            scope: ConnectionScope::Project {
                project_id: project_id.to_owned(),
            },
            environment: EnvironmentTag::Dev,
            read_only: false,
            host: Some("localhost".to_owned()),
            port,
            database,
            username,
            file_path: None,
            ssl: SslConfig::default(),
            ssh: SshTunnelConfig::default(),
            password_storage: PasswordStorage::Prompt,
            pool: PoolConfig::default(),
        };

        if profile.validate().is_ok() {
            out.push(DiscoveredProfile {
                source_file: rel_path.to_path_buf(),
                service: service_name.clone(),
                profile,
            });
        }
    }
}

fn dialect_from_docker_image(image: &str) -> Option<DatabaseDialect> {
    let trimmed = image.trim().to_ascii_lowercase();
    let without_tag = trimmed.split(':').next().unwrap_or(&trimmed);
    let repo_name = without_tag.rsplit('/').next().unwrap_or(without_tag);

    if repo_name == "postgres"
        || repo_name == "postgresql"
        || repo_name.starts_with("postgres-")
        || repo_name == "postgis"
        || repo_name.starts_with("timescaledb")
        || repo_name == "pgvector"
    {
        return Some(DatabaseDialect::Postgres);
    }
    if repo_name == "mariadb" || repo_name.starts_with("mariadb-") {
        return Some(DatabaseDialect::MariaDb);
    }
    if repo_name == "mysql" || repo_name.starts_with("mysql-") || repo_name == "percona" {
        return Some(DatabaseDialect::MySql);
    }
    if repo_name == "mongo"
        || repo_name == "mongodb"
        || repo_name == "mongodb-community-server"
        || repo_name == "percona-server-mongodb"
    {
        return Some(DatabaseDialect::MongoDb);
    }
    if repo_name == "redis"
        || repo_name == "redis-stack"
        || repo_name == "redis-stack-server"
        || repo_name == "valkey"
        || repo_name == "dragonfly"
    {
        return Some(DatabaseDialect::Redis);
    }
    None
}

fn extract_safe_compose_env(node: Option<&YamlNode>) -> BTreeMap<String, String> {
    const SAFE_ENV_KEYS: [&str; 8] = [
        "POSTGRES_DB",
        "POSTGRES_USER",
        "MYSQL_DATABASE",
        "MYSQL_USER",
        "MARIADB_DATABASE",
        "MARIADB_USER",
        "MONGO_INITDB_DATABASE",
        "MONGO_INITDB_ROOT_USERNAME",
    ];
    let mut out = BTreeMap::new();
    let Some(node) = node else {
        return out;
    };

    match node {
        YamlNode::Map(map) => {
            for (k, v) in map {
                if SAFE_ENV_KEYS.contains(&k.as_str())
                    && let Some(raw) = v.as_str()
                    && let Some(clean) = sanitize_non_secret_value(raw)
                {
                    out.insert(k.clone(), clean);
                }
            }
        }
        YamlNode::Seq(items) => {
            for item in items {
                let Some(entry) = item.as_str() else {
                    continue;
                };
                let Some((k, v)) = entry.split_once('=') else {
                    continue;
                };
                let key = k.trim();
                if SAFE_ENV_KEYS.contains(&key)
                    && let Some(clean) = sanitize_non_secret_value(v)
                {
                    out.insert(key.to_owned(), clean);
                }
            }
        }
        YamlNode::Scalar(_) => {}
    }
    out
}

fn extract_compose_host_port(node: &YamlNode, dialect: DatabaseDialect) -> Option<u16> {
    let default_container_port = dialect.default_port()?;
    let items = node.as_seq()?;
    let mut fallback_port = None;

    for item in items {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let without_proto = raw.split('/').next().unwrap_or(raw).trim();
        let parts: Vec<&str> = without_proto.split(':').collect();
        let (published_part, container_part) = match parts.as_slice() {
            [single] => (*single, *single),
            [host, container] | [_, host, container] => (*host, *container),
            _ => continue,
        };
        let Some(published_str) = sanitize_non_secret_value(published_part) else {
            continue;
        };
        let Ok(host_port) = published_str.parse::<u16>() else {
            continue;
        };
        if host_port == 0 {
            continue;
        }
        if fallback_port.is_none() {
            fallback_port = Some(host_port);
        }
        if let Some(c_str) = sanitize_non_secret_value(container_part)
            && c_str.parse::<u16>().ok() == Some(default_container_port)
        {
            return Some(host_port);
        }
    }

    fallback_port
}

// ---------------------------------------------------------------------------
// Spring application.yml extraction
// ---------------------------------------------------------------------------

#[allow(
    clippy::too_many_lines,
    reason = "single-pass Spring YAML extraction handles datasource, mongodb, and redis blocks together"
)]
fn extract_spring_profiles(
    doc: &YamlNode,
    doc_idx: usize,
    rel_path: &Path,
    project_id: &str,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<DiscoveredProfile>,
) {
    let spring_profile = detect_spring_profile_name(doc, rel_path, doc_idx);
    let environment = classify_spring_environment(&spring_profile);
    let read_only = environment == EnvironmentTag::Prod;

    if let Some(datasource) = doc
        .get_path(&["spring", "datasource"])
        .and_then(YamlNode::as_map)
        && let Some(raw_url) = datasource.get("url").and_then(YamlNode::as_str)
        && let Some(parsed) = parse_non_secret_database_url(raw_url)
    {
        let explicit_user = datasource
            .get("username")
            .and_then(YamlNode::as_str)
            .and_then(sanitize_non_secret_value);
        let username = explicit_user.or(parsed.username);

        let service_label = if spring_profile.is_empty() {
            "spring-datasource".to_owned()
        } else {
            format!("spring-{spring_profile}")
        };
        let display_name = if spring_profile.is_empty() {
            "Spring Datasource".to_owned()
        } else {
            format!("Spring ({spring_profile})")
        };

        let id = unique_profile_id(seen_ids, "spring", &service_label);
        let profile = ConnectionProfile {
            id,
            name: display_name,
            dialect: parsed.dialect,
            scope: ConnectionScope::Project {
                project_id: project_id.to_owned(),
            },
            environment,
            read_only,
            host: parsed.host,
            port: parsed.port,
            database: parsed.database,
            username,
            file_path: parsed.file_path,
            ssl: SslConfig::default(),
            ssh: SshTunnelConfig::default(),
            password_storage: PasswordStorage::Prompt,
            pool: PoolConfig::default(),
        };

        if profile.validate().is_ok() {
            out.push(DiscoveredProfile {
                source_file: rel_path.to_path_buf(),
                service: service_label,
                profile,
            });
        }
    }

    // Spring Data MongoDB (`spring.data.mongodb.{uri, host, port, database, username}`).
    if let Some(mongo) = doc
        .get_path(&["spring", "data", "mongodb"])
        .and_then(YamlNode::as_map)
    {
        let parsed = mongo
            .get("uri")
            .and_then(YamlNode::as_str)
            .and_then(parse_non_secret_database_url)
            .filter(|p| p.dialect == DatabaseDialect::MongoDb);
        let host = mongo
            .get("host")
            .and_then(YamlNode::as_str)
            .and_then(sanitize_non_secret_value)
            .or_else(|| parsed.as_ref().and_then(|p| p.host.clone()));
        let port = mongo
            .get("port")
            .and_then(YamlNode::as_str)
            .and_then(sanitize_non_secret_value)
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .or_else(|| parsed.as_ref().and_then(|p| p.port))
            .or_else(|| DatabaseDialect::MongoDb.default_port());
        let database = mongo
            .get("database")
            .and_then(YamlNode::as_str)
            .and_then(sanitize_non_secret_value)
            .or_else(|| parsed.as_ref().and_then(|p| p.database.clone()));
        let username = mongo
            .get("username")
            .and_then(YamlNode::as_str)
            .and_then(sanitize_non_secret_value)
            .or_else(|| parsed.as_ref().and_then(|p| p.username.clone()));

        if host.is_some() || database.is_some() {
            let service_label = format!("spring-mongodb-{spring_profile}");
            let display_name = format!("Spring MongoDB ({spring_profile})");
            let id = unique_profile_id(seen_ids, "spring-mongo", &service_label);
            let profile = ConnectionProfile {
                id,
                name: display_name,
                dialect: DatabaseDialect::MongoDb,
                scope: ConnectionScope::Project {
                    project_id: project_id.to_owned(),
                },
                environment,
                read_only,
                host: Some(host.unwrap_or_else(|| "localhost".to_owned())),
                port,
                database,
                username,
                file_path: None,
                ssl: SslConfig::default(),
                ssh: SshTunnelConfig::default(),
                password_storage: PasswordStorage::Prompt,
                pool: PoolConfig::default(),
            };
            if profile.validate().is_ok() {
                out.push(DiscoveredProfile {
                    source_file: rel_path.to_path_buf(),
                    service: service_label,
                    profile,
                });
            }
        }
    }

    // Spring Data Redis (`spring.data.redis.*` or legacy `spring.redis.*`).
    let redis_map = doc
        .get_path(&["spring", "data", "redis"])
        .or_else(|| doc.get_path(&["spring", "redis"]))
        .and_then(YamlNode::as_map);
    if let Some(redis) = redis_map {
        let parsed = redis
            .get("url")
            .and_then(YamlNode::as_str)
            .and_then(parse_non_secret_database_url)
            .filter(|p| p.dialect == DatabaseDialect::Redis);
        let host = redis
            .get("host")
            .and_then(YamlNode::as_str)
            .and_then(sanitize_non_secret_value)
            .or_else(|| parsed.as_ref().and_then(|p| p.host.clone()));
        let port = redis
            .get("port")
            .and_then(YamlNode::as_str)
            .and_then(sanitize_non_secret_value)
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .or_else(|| parsed.as_ref().and_then(|p| p.port))
            .or_else(|| DatabaseDialect::Redis.default_port());
        let database = redis
            .get("database")
            .and_then(YamlNode::as_str)
            .and_then(sanitize_non_secret_value)
            .or_else(|| parsed.as_ref().and_then(|p| p.database.clone()));
        let username = redis
            .get("username")
            .and_then(YamlNode::as_str)
            .and_then(sanitize_non_secret_value)
            .or_else(|| parsed.as_ref().and_then(|p| p.username.clone()));

        if host.is_some() || parsed.is_some() || database.is_some() {
            let service_label = format!("spring-redis-{spring_profile}");
            let display_name = format!("Spring Redis ({spring_profile})");
            let id = unique_profile_id(seen_ids, "spring-redis", &service_label);
            let profile = ConnectionProfile {
                id,
                name: display_name,
                dialect: DatabaseDialect::Redis,
                scope: ConnectionScope::Project {
                    project_id: project_id.to_owned(),
                },
                environment,
                read_only,
                host: Some(host.unwrap_or_else(|| "localhost".to_owned())),
                port,
                database,
                username,
                file_path: None,
                ssl: SslConfig::default(),
                ssh: SshTunnelConfig::default(),
                password_storage: PasswordStorage::Prompt,
                pool: PoolConfig::default(),
            };
            if profile.validate().is_ok() {
                out.push(DiscoveredProfile {
                    source_file: rel_path.to_path_buf(),
                    service: service_label,
                    profile,
                });
            }
        }
    }
}

fn detect_spring_profile_name(doc: &YamlNode, rel_path: &Path, doc_idx: usize) -> String {
    if let Some(active) = doc
        .get_path(&["spring", "config", "activate", "on-profile"])
        .and_then(YamlNode::as_str)
        .and_then(sanitize_non_secret_value)
    {
        return active;
    }
    if let Some(legacy) = doc
        .get_path(&["spring", "profiles"])
        .and_then(YamlNode::as_str)
        .and_then(sanitize_non_secret_value)
    {
        return legacy;
    }
    if let Some(stem) = rel_path.file_stem().and_then(|s| s.to_str())
        && let Some(suffix) = stem.strip_prefix("application-")
        && !suffix.is_empty()
    {
        return suffix.to_owned();
    }
    if doc_idx > 0 {
        return format!("profile-{doc_idx}");
    }
    "default".to_owned()
}

fn classify_spring_environment(profile_name: &str) -> EnvironmentTag {
    let lower = profile_name.to_ascii_lowercase();
    if lower.contains("prod") {
        EnvironmentTag::Prod
    } else if lower.contains("stag") || lower == "stg" {
        EnvironmentTag::Staging
    } else {
        EnvironmentTag::Dev
    }
}

struct ParsedUrl {
    dialect: DatabaseDialect,
    host: Option<String>,
    port: Option<u16>,
    database: Option<String>,
    username: Option<String>,
    file_path: Option<PathBuf>,
}

fn parse_non_secret_database_url(raw: &str) -> Option<ParsedUrl> {
    let cleaned = raw.trim();
    let without_jdbc = cleaned.strip_prefix("jdbc:").unwrap_or(cleaned);

    if let Some(rest) = without_jdbc.strip_prefix("sqlite:") {
        let no_query = rest.split('?').next().unwrap_or(rest);
        let path_raw = no_query.strip_prefix("//").unwrap_or(no_query);
        let path = sanitize_non_secret_value(path_raw)?;
        return Some(ParsedUrl {
            dialect: DatabaseDialect::Sqlite,
            host: None,
            port: None,
            database: None,
            username: None,
            file_path: Some(PathBuf::from(path)),
        });
    }

    let (scheme, after_scheme) = without_jdbc.split_once("://")?;
    let dialect = match scheme.to_ascii_lowercase().as_str() {
        "postgresql" | "postgres" => DatabaseDialect::Postgres,
        "mysql" => DatabaseDialect::MySql,
        "mariadb" => DatabaseDialect::MariaDb,
        "mongodb" | "mongodb+srv" => DatabaseDialect::MongoDb,
        "redis" | "rediss" => DatabaseDialect::Redis,
        _ => return None,
    };

    // Strip query string and fragment immediately so query secrets are never inspected.
    let no_query = after_scheme
        .split(['?', '#'])
        .next()
        .unwrap_or(after_scheme);

    let (authority, db_part) = match no_query.split_once('/') {
        Some((auth, db)) => (auth, Some(db)),
        None => (no_query, None),
    };

    // Handle optional userinfo (`user[:password]@host[:port]`).
    // Password portion after `:` is unconditionally discarded and never stored.
    let (username, host_port) = match authority.rsplit_once('@') {
        Some((userinfo, hp)) => {
            let user_raw = userinfo.split_once(':').map_or(userinfo, |(u, _)| u);
            let user = sanitize_non_secret_value(user_raw);
            (user, hp)
        }
        None => (None, authority),
    };

    let (host_raw, port_raw) = split_host_port(host_port);
    let host = sanitize_non_secret_value(host_raw).unwrap_or_else(|| "localhost".to_owned());
    let port = port_raw
        .and_then(sanitize_non_secret_value)
        .and_then(|p| p.parse::<u16>().ok())
        .filter(|&p| p > 0)
        .or_else(|| dialect.default_port());
    let database = db_part.and_then(sanitize_non_secret_value);

    Some(ParsedUrl {
        dialect,
        host: Some(host),
        port,
        database,
        username,
        file_path: None,
    })
}

fn split_host_port(host_port: &str) -> (&str, Option<&str>) {
    // Support placeholder inside host:port such as `${DB_HOST:localhost}:${DB_PORT:5432}`
    // by only splitting on `:` outside `${...}` braces.
    let mut brace_depth = 0usize;
    let bytes = host_port.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b':' if brace_depth == 0 => {
                return (&host_port[..i], Some(&host_port[i + 1..]));
            }
            _ => {}
        }
    }
    (host_port, None)
}

/// Resolves safe non-secret scalar values, expanding `${VAR:default}` only when `VAR`
/// does not look like a secret key, and discarding unresolved `${...}` placeholders.
fn sanitize_non_secret_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }

    if let Some(inner) = trimmed.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        let (var_name, default_val) = inner.split_once(':')?;
        if is_secret_key_name(var_name) {
            return None;
        }
        let cleaned_default = default_val.trim();
        if cleaned_default.is_empty() || cleaned_default.contains("${") {
            return None;
        }
        return Some(cleaned_default.to_owned());
    }

    if trimmed.contains("${") {
        return None;
    }

    Some(trimmed.to_owned())
}

fn is_secret_key_name(key: &str) -> bool {
    const SECRET_TOKENS: [&str; 10] = [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "apikey",
        "api_key",
        "credential",
        "private_key",
        "private-key",
    ];
    let lower = key.to_ascii_lowercase();
    SECRET_TOKENS.iter().any(|tok| lower.contains(tok))
}

fn unique_profile_id(seen: &mut HashSet<String>, prefix: &str, name: &str) -> String {
    let slug = sanitize_slug(name);
    let base = if slug.is_empty() {
        format!("discovered-{prefix}")
    } else {
        format!("discovered-{prefix}-{slug}")
    };
    if seen.insert(base.clone()) {
        return base;
    }
    for n in 2usize.. {
        let candidate = format!("{base}-{n}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
    }
    base
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert discovery invariants directly"
)]
mod tests {
    use std::path::PathBuf;

    use kova_config::{ConnectionScope, DatabaseDialect, EnvironmentTag};
    use tempfile::TempDir;

    use super::{discover_project_databases, discover_project_databases_for_project};

    const SECRET_SENTINEL: &str = "SUPER_SECRET_SENTINEL_994821";

    #[test]
    fn discovers_compose_without_leaking_secrets() {
        let dir = TempDir::new().expect("tempdir");

        let compose = format!(
            r#"
services:
  postgres:
    image: postgres:16-alpine
    ports:
      - "5433:5432"
    environment:
      POSTGRES_DB: orders_dev
      POSTGRES_USER: app_user
      POSTGRES_PASSWORD: {SECRET_SENTINEL}
  mariadb:
    image: mariadb:11
    ports:
      - "127.0.0.1:3307:3306"
    environment:
      - MARIADB_DATABASE=billing
      - MARIADB_USER=billing_user
      - MARIADB_ROOT_PASSWORD={SECRET_SENTINEL}
  redis:
    image: redis:7
  nginx:
    image: nginx:alpine
"#
        );
        std::fs::write(dir.path().join("docker-compose.yml"), compose).expect("write compose");

        let found = discover_project_databases_for_project(dir.path(), "proj-orders")
            .expect("discover must succeed");
        assert_eq!(found.len(), 3);

        let debug_dump = format!("{found:#?}");
        assert!(
            !debug_dump.contains(SECRET_SENTINEL),
            "secret sentinel leaked into discovered profiles: {debug_dump}"
        );

        let pg = found
            .iter()
            .find(|d| d.service == "postgres")
            .expect("compose postgres");
        assert_eq!(pg.source_file, PathBuf::from("docker-compose.yml"));
        assert_eq!(pg.profile.dialect, DatabaseDialect::Postgres);
        assert_eq!(pg.profile.port, Some(5433));
        assert_eq!(pg.profile.database.as_deref(), Some("orders_dev"));
        assert_eq!(pg.profile.username.as_deref(), Some("app_user"));
        assert_eq!(
            pg.profile.scope,
            ConnectionScope::Project {
                project_id: "proj-orders".to_owned()
            }
        );

        let maria = found
            .iter()
            .find(|d| d.service == "mariadb")
            .expect("compose mariadb");
        assert_eq!(maria.profile.dialect, DatabaseDialect::MariaDb);
        assert_eq!(maria.profile.port, Some(3307));
        assert_eq!(maria.profile.database.as_deref(), Some("billing"));
        assert_eq!(maria.profile.username.as_deref(), Some("billing_user"));

        let redis = found
            .iter()
            .find(|d| d.service == "redis")
            .expect("compose redis");
        assert_eq!(redis.profile.dialect, DatabaseDialect::Redis);
        assert_eq!(redis.profile.port, Some(6379));
    }

    #[test]
    fn discovers_spring_without_leaking_secrets() {
        let dir = TempDir::new().expect("tempdir");

        let resources = dir.path().join("src/main/resources");
        std::fs::create_dir_all(&resources).expect("mkdir resources");
        let spring = format!(
            r"
spring:
  datasource:
    url: jdbc:postgresql://admin:{SECRET_SENTINEL}@db.local:5432/payments?password={SECRET_SENTINEL}
    username: payments_svc
    password: {SECRET_SENTINEL}
---
spring:
  config:
    activate:
      on-profile: prod
  datasource:
    url: jdbc:mysql://${{DB_HOST:prod-db.internal}}:${{DB_PORT:3306}}/ledger
    username: ${{DB_USER:ledger_ro}}
    password: ${{DB_PASSWORD:{SECRET_SENTINEL}}}
"
        );
        std::fs::write(resources.join("application.yml"), spring).expect("write application.yml");

        let found = discover_project_databases_for_project(dir.path(), "proj-orders")
            .expect("discover must succeed");
        assert_eq!(found.len(), 2);

        let debug_dump = format!("{found:#?}");
        assert!(
            !debug_dump.contains(SECRET_SENTINEL),
            "secret sentinel leaked into discovered profiles: {debug_dump}"
        );

        let spring_default = found
            .iter()
            .find(|d| d.service == "spring-default")
            .expect("spring default");
        assert_eq!(spring_default.profile.dialect, DatabaseDialect::Postgres);
        assert_eq!(spring_default.profile.host.as_deref(), Some("db.local"));
        assert_eq!(spring_default.profile.database.as_deref(), Some("payments"));
        assert_eq!(
            spring_default.profile.username.as_deref(),
            Some("payments_svc")
        );
        assert!(
            !spring_default
                .profile
                .preview_url()
                .contains(SECRET_SENTINEL)
        );

        let spring_prod = found
            .iter()
            .find(|d| d.service == "spring-prod")
            .expect("spring prod");
        assert_eq!(spring_prod.profile.dialect, DatabaseDialect::MySql);
        assert_eq!(
            spring_prod.profile.host.as_deref(),
            Some("prod-db.internal")
        );
        assert_eq!(spring_prod.profile.database.as_deref(), Some("ledger"));
        assert_eq!(spring_prod.profile.username.as_deref(), Some("ledger_ro"));
        assert_eq!(spring_prod.profile.environment, EnvironmentTag::Prod);
        assert!(spring_prod.profile.read_only);
    }

    #[test]
    fn unresolved_placeholders_are_omitted_and_malformed_yaml_redacts_secrets() {
        let dir = TempDir::new().expect("tempdir");

        // Unresolved placeholders should not leak into host/db/username.
        let placeholders = r"
spring:
  datasource:
    url: jdbc:postgresql://${DB_HOST}/${DB_NAME}
    username: ${DB_USER}
";
        std::fs::write(dir.path().join("application.yaml"), placeholders).expect("write yaml");
        let found = discover_project_databases(dir.path()).expect("discover placeholders");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].profile.host.as_deref(), Some("localhost"));
        assert_eq!(found[0].profile.database, None);
        assert_eq!(found[0].profile.username, None);
        assert!(matches!(
            found[0].profile.scope,
            ConnectionScope::Project { .. }
        ));

        // Malformed YAML containing a secret sentinel must fail without echoing the sentinel.
        let bad_yaml = format!("spring:\n  datasource:\n    password: \"{SECRET_SENTINEL}\n");
        std::fs::write(dir.path().join("docker-compose.yml"), bad_yaml).expect("write bad yaml");
        let err = discover_project_databases(dir.path()).expect_err("malformed yaml must fail");
        let err_msg = format!("{err} / {err:?}");
        assert!(
            !err_msg.contains(SECRET_SENTINEL),
            "secret sentinel leaked into error message: {err_msg}"
        );
    }
}
