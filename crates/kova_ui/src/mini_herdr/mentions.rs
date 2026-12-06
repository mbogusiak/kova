//! Context-scoped `@project`, `@file`, and `@db:source/table` mention completion (`KOVA-103`).
//!
//! Boundary invariant:
//! - Every mention resolves strictly against the active `(ProjectId, WorktreeId)` context and
//!   the active project's visible database sources.
//! - `@db:source/table` is **context completion only**: it inserts a non-secret reference token
//!   into the prompt and never executes SQL, never generates DDL (`KOVA-107`), and never hands
//!   off query results (`KOVA-109`).

use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use kova_config::redact_sensitive_text;
use kova_core::WorktreeContextKey;

use crate::database::{DatabaseExplorerModel, LoadState};

/// Supported `@` mention categories in Mini-Herdr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MentionKind {
    /// Active project / worktree context (`@project:<name>`).
    Project,
    /// Relative file path inside the active worktree (`@file:<rel_path>`).
    File,
    /// Active project's database source or table (`@db:<source>` / `@db:<source>/<table>`).
    /// Context completion only — never triggers DDL or query execution.
    Db,
}

impl MentionKind {
    /// Short badge label shown in the mention completion popup.
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Project => "PROJECT",
            Self::File => "FILE",
            Self::Db => "DB",
        }
    }
}

/// Non-secret database source metadata exposed to `@db:` mention completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionDbSource {
    /// Stable data source identifier.
    pub source_id: String,
    /// Human-readable source name (e.g. `"local-pg"`).
    pub name: String,
    /// Database engine label (e.g. `"PostgreSQL"`).
    pub engine: String,
    /// Environment badge (e.g. `"LOCAL"`, `"STAGING"`, `"PROD"`).
    pub environment: String,
    /// Qualified table or view names discovered in this source (e.g. `"public.orders"`).
    pub tables: Vec<String>,
}

/// Active worktree + project context used to scope `@project`, `@file`, and `@db` mentions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionContext {
    /// Active `(ProjectId, WorktreeId)` pair.
    pub worktree_key: WorktreeContextKey,
    /// Display name of the active project.
    pub project_name: String,
    /// Checked-out branch name of the active worktree.
    pub worktree_branch: String,
    /// Physical root directory of the active worktree.
    pub worktree_root: PathBuf,
    /// Relative file paths belonging strictly to the active worktree.
    pub files: Vec<String>,
    /// Database sources visible strictly to the active project.
    pub db_sources: Vec<MentionDbSource>,
}

/// Active `@...` token located at the composer cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionTrigger {
    /// Byte range in the composer text (including the leading `@`) to replace.
    pub replace_range: Range<usize>,
    /// Substring immediately following `@`.
    pub raw_query: String,
}

/// One completion candidate shown in the Mini-Herdr `@` mention popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionCandidate {
    /// Category of the mention.
    pub kind: MentionKind,
    /// Canonical token inserted into the composer on acceptance.
    pub insert_text: String,
    /// Primary label rendered in the popup.
    pub label: String,
    /// Secondary context detail (redacted, non-secret).
    pub detail: String,
}

/// Result of validating a mention token against the active [`MentionContext`].
///
/// Strictly represents context completion metadata — never carries executable DDL or query
/// results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMention {
    /// Mention category.
    pub kind: MentionKind,
    /// Canonical validated token.
    pub token: String,
    /// Non-secret human-readable context description.
    pub summary: String,
}

/// Errors returned when validating a mention token against the active [`MentionContext`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionResolutionError {
    /// Token does not start with `@project`, `@file`, or `@db`.
    UnsupportedMention {
        /// Original mention token.
        token: String,
    },
    /// Token references a project, file, or DB source/table outside the active context.
    OutsideActiveContext {
        /// Mention category.
        kind: MentionKind,
        /// Original mention token.
        token: String,
    },
    /// `@file:` token contained `..` traversal components.
    PathTraversalRejected {
        /// Original mention token.
        token: String,
    },
}

impl std::fmt::Display for MentionResolutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedMention { token } => {
                write!(f, "unsupported mention `{token}`")
            }
            Self::OutsideActiveContext { kind, token } => {
                write!(
                    f,
                    "{} mention `{token}` is outside the active worktree/project context",
                    kind.badge()
                )
            }
            Self::PathTraversalRejected { token } => {
                write!(
                    f,
                    "file mention `{token}` contains forbidden `..` traversal"
                )
            }
        }
    }
}

impl std::error::Error for MentionResolutionError {}

/// Extracts non-secret [`MentionDbSource`] entries from [`DatabaseExplorerModel::visible_sources`].
///
/// Only sources visible to the explorer's active project are returned; credentials and secrets
/// are never read or exposed.
#[must_use]
pub fn build_db_mention_sources(explorer: &DatabaseExplorerModel) -> Vec<MentionDbSource> {
    let mut out = Vec::new();
    for entry in explorer.visible_sources() {
        let cfg = &entry.summary.config;
        let mut tables = Vec::new();
        if let LoadState::Loaded(schemas) = &entry.schemas {
            for schema in schemas {
                if let LoadState::Loaded(objects) = &schema.objects_state {
                    for table in &objects.tables {
                        let qualified = if schema.name.is_empty() {
                            table.name.clone()
                        } else {
                            format!("{}.{}", schema.name, table.name)
                        };
                        tables.push(redact_sensitive_text(&qualified));
                    }
                    for view in &objects.views {
                        let qualified = if schema.name.is_empty() {
                            view.name.clone()
                        } else {
                            format!("{}.{}", schema.name, view.name)
                        };
                        tables.push(redact_sensitive_text(&qualified));
                    }
                }
            }
        }
        out.push(MentionDbSource {
            source_id: cfg.id.0.clone(),
            name: redact_sensitive_text(&cfg.name),
            engine: cfg.engine.display_name().to_owned(),
            environment: cfg.environment.badge_label().unwrap_or("LOCAL").to_owned(),
            tables,
        });
    }
    out
}

/// Locates an active `@...` mention trigger immediately preceding `cursor_byte`.
#[must_use]
pub fn find_active_mention_trigger(input: &str, cursor_byte: usize) -> Option<MentionTrigger> {
    let clamped = cursor_byte.min(input.len());
    if !input.is_char_boundary(clamped) {
        return None;
    }
    let before = &input[..clamped];
    let at_pos = before.rfind('@')?;
    // Ensure `@` is at start of input or preceded by whitespace or opening punctuation.
    if at_pos > 0 {
        let prev = before[..at_pos].chars().next_back()?;
        if !prev.is_whitespace() && !matches!(prev, '(' | '[' | '{' | ',' | ';') {
            return None;
        }
    }
    let raw_query = &before[at_pos + 1..];
    if raw_query.chars().any(char::is_whitespace) {
        return None;
    }
    Some(MentionTrigger {
        replace_range: at_pos..clamped,
        raw_query: raw_query.to_owned(),
    })
}

/// Produces context-scoped completion candidates for the `@` trigger at `cursor_byte`.
///
/// Only items from `ctx` (active project, active worktree files, active project's DB sources)
/// are ever returned.
#[must_use]
pub fn complete_mentions(
    input: &str,
    cursor_byte: usize,
    ctx: &MentionContext,
) -> Vec<MentionCandidate> {
    let Some(trigger) = find_active_mention_trigger(input, cursor_byte) else {
        return Vec::new();
    };
    let query = trigger.raw_query.as_str();
    let lower = query.to_ascii_lowercase();

    if let Some(file_filter) = strip_prefix_ignore_ascii_case(query, "file:") {
        return complete_file_mentions(file_filter, ctx);
    }
    if let Some(db_filter) = strip_prefix_ignore_ascii_case(query, "db:") {
        return complete_db_mentions(db_filter, ctx);
    }
    if let Some(project_filter) = strip_prefix_ignore_ascii_case(query, "project:") {
        return complete_project_mentions(project_filter, ctx);
    }

    let mut candidates = Vec::new();
    if lower.is_empty() || "project".starts_with(&lower) {
        candidates.extend(complete_project_mentions("", ctx));
    }
    if lower.is_empty() || "file".starts_with(&lower) {
        candidates.extend(complete_file_mentions("", ctx).into_iter().take(6));
    }
    if lower.is_empty() || "db".starts_with(&lower) {
        candidates.extend(complete_db_mentions("", ctx).into_iter().take(6));
    }
    candidates
}

/// Replaces the active `@...` trigger at `cursor_byte` with `candidate.insert_text` and a trailing space.
#[must_use]
pub fn apply_mention_completion(
    input: &str,
    cursor_byte: usize,
    candidate: &MentionCandidate,
) -> (String, usize) {
    let Some(trigger) = find_active_mention_trigger(input, cursor_byte) else {
        return (input.to_owned(), cursor_byte.min(input.len()));
    };
    let mut next = String::with_capacity(input.len() + candidate.insert_text.len() + 1);
    next.push_str(&input[..trigger.replace_range.start]);
    next.push_str(&candidate.insert_text);
    next.push(' ');
    let new_cursor = next.len();
    next.push_str(&input[trigger.replace_range.end..]);
    (next, new_cursor)
}

/// Validates a single mention token (`@project:...`, `@file:...`, or `@db:source[/table]`)
/// strictly against `ctx`.
///
/// # Errors
/// Returns [`MentionResolutionError`] if the mention kind is unsupported, contains `..`
/// traversal, or refers to a project/file/DB source outside the active context.
pub fn resolve_mention_in_context(
    token: &str,
    ctx: &MentionContext,
) -> Result<ResolvedMention, MentionResolutionError> {
    let trimmed = token.trim();
    if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "@project") {
        let target = rest.strip_prefix(':').unwrap_or(rest).trim();
        if target.is_empty()
            || target.eq_ignore_ascii_case(&ctx.project_name)
            || target == ctx.worktree_key.project_id.as_str()
        {
            return Ok(ResolvedMention {
                kind: MentionKind::Project,
                token: format!("@project:{}", ctx.project_name),
                summary: format!(
                    "Project {} (worktree {})",
                    ctx.project_name, ctx.worktree_branch
                ),
            });
        }
        return Err(MentionResolutionError::OutsideActiveContext {
            kind: MentionKind::Project,
            token: trimmed.to_owned(),
        });
    }

    if let Some(raw_file) = strip_prefix_ignore_ascii_case(trimmed, "@file:") {
        let file = raw_file.trim();
        if file.is_empty() {
            return Err(MentionResolutionError::OutsideActiveContext {
                kind: MentionKind::File,
                token: trimmed.to_owned(),
            });
        }
        for comp in Path::new(file).components() {
            if matches!(comp, Component::ParentDir | Component::RootDir) {
                return Err(MentionResolutionError::PathTraversalRejected {
                    token: trimmed.to_owned(),
                });
            }
        }
        let normalized = normalize_rel_path(file);
        if ctx
            .files
            .iter()
            .any(|candidate| normalize_rel_path(candidate) == normalized)
        {
            return Ok(ResolvedMention {
                kind: MentionKind::File,
                token: format!("@file:{normalized}"),
                summary: format!("File {normalized} in worktree {}", ctx.worktree_branch),
            });
        }
        return Err(MentionResolutionError::OutsideActiveContext {
            kind: MentionKind::File,
            token: trimmed.to_owned(),
        });
    }

    if let Some(raw_db) = strip_prefix_ignore_ascii_case(trimmed, "@db:") {
        return resolve_db_mention(trimmed, raw_db.trim(), ctx);
    }

    Err(MentionResolutionError::UnsupportedMention {
        token: trimmed.to_owned(),
    })
}

fn resolve_db_mention(
    trimmed: &str,
    spec: &str,
    ctx: &MentionContext,
) -> Result<ResolvedMention, MentionResolutionError> {
    if spec.is_empty() {
        return Err(MentionResolutionError::OutsideActiveContext {
            kind: MentionKind::Db,
            token: trimmed.to_owned(),
        });
    }
    let (source_key, table_opt) = match spec.split_once('/') {
        Some((src, tbl)) => (src.trim(), Some(tbl.trim())),
        None => (spec, None),
    };
    let Some(source) = ctx.db_sources.iter().find(|s| {
        s.name.eq_ignore_ascii_case(source_key) || s.source_id.eq_ignore_ascii_case(source_key)
    }) else {
        return Err(MentionResolutionError::OutsideActiveContext {
            kind: MentionKind::Db,
            token: trimmed.to_owned(),
        });
    };
    if let Some(table) = table_opt {
        if table.is_empty() {
            return Err(MentionResolutionError::OutsideActiveContext {
                kind: MentionKind::Db,
                token: trimmed.to_owned(),
            });
        }
        let Some(matched_table) = source.tables.iter().find(|t| {
            t.eq_ignore_ascii_case(table) || short_table_name(t).eq_ignore_ascii_case(table)
        }) else {
            return Err(MentionResolutionError::OutsideActiveContext {
                kind: MentionKind::Db,
                token: trimmed.to_owned(),
            });
        };
        return Ok(ResolvedMention {
            kind: MentionKind::Db,
            token: format!("@db:{}/{matched_table}", source.name),
            summary: format!(
                "Context reference: {} ({}, {}) table {matched_table}",
                source.name, source.engine, source.environment
            ),
        });
    }
    Ok(ResolvedMention {
        kind: MentionKind::Db,
        token: format!("@db:{}", source.name),
        summary: format!(
            "Context reference: {} ({}, {})",
            source.name, source.engine, source.environment
        ),
    })
}

/// Extracts all `@project...`, `@file:...`, and `@db:...` tokens present in `text`.
#[must_use]
pub fn extract_mentions_from_text(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| word.trim_matches(|ch: char| matches!(ch, ',' | ';' | ')' | '(' | ']' | '[')))
        .filter(|tok| {
            strip_prefix_ignore_ascii_case(tok, "@project").is_some()
                || strip_prefix_ignore_ascii_case(tok, "@file:").is_some()
                || strip_prefix_ignore_ascii_case(tok, "@db:").is_some()
        })
        .map(str::to_owned)
        .collect()
}

fn complete_project_mentions(filter: &str, ctx: &MentionContext) -> Vec<MentionCandidate> {
    let filter_lower = filter.to_ascii_lowercase();
    if !filter_lower.is_empty()
        && !ctx
            .project_name
            .to_ascii_lowercase()
            .contains(&filter_lower)
    {
        return Vec::new();
    }
    vec![MentionCandidate {
        kind: MentionKind::Project,
        insert_text: format!("@project:{}", ctx.project_name),
        label: format!("@project:{}", ctx.project_name),
        detail: format!("Active worktree: {}", ctx.worktree_branch),
    }]
}

fn complete_file_mentions(filter: &str, ctx: &MentionContext) -> Vec<MentionCandidate> {
    let filter_lower = filter.to_ascii_lowercase();
    let mut out = Vec::new();
    for file in &ctx.files {
        let normalized = normalize_rel_path(file);
        if filter_lower.is_empty() || normalized.to_ascii_lowercase().contains(&filter_lower) {
            out.push(MentionCandidate {
                kind: MentionKind::File,
                insert_text: format!("@file:{normalized}"),
                label: normalized,
                detail: format!("Worktree {}", ctx.worktree_branch),
            });
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

fn complete_db_mentions(filter: &str, ctx: &MentionContext) -> Vec<MentionCandidate> {
    let filter_lower = filter.to_ascii_lowercase();
    let split_filter = filter_lower.split_once('/');
    let mut out = Vec::new();
    for source in &ctx.db_sources {
        let src_lower = source.name.to_ascii_lowercase();
        let src_token = format!("@db:{}", source.name);
        if split_filter.is_none() && (filter_lower.is_empty() || src_lower.contains(&filter_lower))
        {
            out.push(MentionCandidate {
                kind: MentionKind::Db,
                insert_text: src_token.clone(),
                label: src_token,
                detail: format!("{} · {} (context only)", source.engine, source.environment),
            });
        }
        for table in &source.tables {
            let pair = format!("{}/{table}", source.name);
            let matched = match split_filter {
                Some((src_q, tbl_q)) => {
                    let src_ok = src_q.is_empty() || src_lower.contains(src_q);
                    let tbl_lower = table.to_ascii_lowercase();
                    let short_lower = short_table_name(table).to_ascii_lowercase();
                    let tbl_ok = tbl_q.is_empty()
                        || tbl_lower.contains(tbl_q)
                        || short_lower.contains(tbl_q);
                    src_ok && tbl_ok
                }
                None => {
                    filter_lower.is_empty() || pair.to_ascii_lowercase().contains(&filter_lower)
                }
            };
            if matched {
                let token = format!("@db:{pair}");
                out.push(MentionCandidate {
                    kind: MentionKind::Db,
                    insert_text: token.clone(),
                    label: token,
                    detail: format!("{} · {} table", source.engine, source.environment),
                });
                if out.len() >= 16 {
                    return out;
                }
            }
        }
    }
    out
}

fn strip_prefix_ignore_ascii_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() || !input.is_char_boundary(prefix.len()) {
        return None;
    }
    input[..prefix.len()]
        .eq_ignore_ascii_case(prefix)
        .then_some(&input[prefix.len()..])
}

fn normalize_rel_path(path: &str) -> String {
    path.trim_start_matches("./").replace('\\', "/")
}

fn short_table_name(qualified: &str) -> &str {
    qualified.rsplit_once('.').map_or(qualified, |(_, tbl)| tbl)
}

#[cfg(test)]
mod tests {
    use kova_core::{ProjectId, WorktreeId};

    use super::*;

    fn sample_context() -> MentionContext {
        let base = std::env::temp_dir().join(format!("kova-103-m-ids-{}", std::process::id()));
        let proj_dir = base.join("proj-alpha");
        let wt_dir = base.join("wt-feat");
        drop(std::fs::create_dir_all(&proj_dir));
        drop(std::fs::create_dir_all(&wt_dir));
        let worktree_key = if let Ok(paths) = kova_config::KovaPaths::from_roots(
            base.join("cfg"),
            base.join("data"),
            base.join("cache"),
        ) && let Ok(pid) = ProjectId::from_root(&proj_dir, &paths)
            && let Ok(wid) = WorktreeId::from_root(&wt_dir, &paths)
        {
            WorktreeContextKey::new(pid, wid)
        } else {
            unreachable!("temp dir ids should always resolve")
        };
        MentionContext {
            worktree_key,
            project_name: "alpha".to_owned(),
            worktree_branch: "feat/KOVA-103".to_owned(),
            worktree_root: PathBuf::from("/tmp/alpha-feat"),
            files: vec![
                "src/main.rs".to_owned(),
                "crates/kova_ui/src/lib.rs".to_owned(),
            ],
            db_sources: vec![MentionDbSource {
                source_id: "src-local".to_owned(),
                name: "local-pg".to_owned(),
                engine: "PostgreSQL".to_owned(),
                environment: "LOCAL".to_owned(),
                tables: vec!["public.orders".to_owned(), "public.users".to_owned()],
            }],
        }
    }

    #[test]
    fn completes_and_resolves_only_active_context_mentions() {
        let ctx = sample_context();

        let file_candidates = complete_mentions("check @file:lib", 15, &ctx);
        assert_eq!(file_candidates.len(), 1);
        assert_eq!(
            file_candidates[0].insert_text,
            "@file:crates/kova_ui/src/lib.rs"
        );

        let db_candidates = complete_mentions("inspect @db:local-pg/ord", 24, &ctx);
        assert_eq!(db_candidates.len(), 1);
        assert_eq!(db_candidates[0].insert_text, "@db:local-pg/public.orders");

        let resolved_db = resolve_mention_in_context("@db:local-pg/public.orders", &ctx);
        assert!(resolved_db.is_ok());

        // Rejects DB source belonging to another project.
        let other_db = resolve_mention_in_context("@db:beta-prod/public.secrets", &ctx);
        assert!(matches!(
            other_db,
            Err(MentionResolutionError::OutsideActiveContext {
                kind: MentionKind::Db,
                ..
            })
        ));

        // Rejects file belonging to another worktree or path traversal.
        let other_file = resolve_mention_in_context("@file:other_worktree.rs", &ctx);
        assert!(matches!(
            other_file,
            Err(MentionResolutionError::OutsideActiveContext {
                kind: MentionKind::File,
                ..
            })
        ));
        let traversal = resolve_mention_in_context("@file:../main/src/main.rs", &ctx);
        assert!(matches!(
            traversal,
            Err(MentionResolutionError::PathTraversalRejected { .. })
        ));
    }

    #[test]
    fn applies_completion_and_advances_cursor() {
        let ctx = sample_context();
        let candidates = complete_mentions("look at @db:local-pg/ord now", 24, &ctx);
        assert_eq!(candidates.len(), 1);
        let (updated, cursor) =
            apply_mention_completion("look at @db:local-pg/ord now", 24, &candidates[0]);
        assert_eq!(updated, "look at @db:local-pg/public.orders  now");
        assert_eq!(cursor, "look at @db:local-pg/public.orders ".len());
    }
}
