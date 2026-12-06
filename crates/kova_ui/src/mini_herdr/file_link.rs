//! `File:line[:col]` detection and worktree-scoped path routing for Mini-Herdr (`KOVA-103`).
//!
//! Ensures clicking a `File:line` reference in agent/shell output opens the file strictly
//! inside the matching physical worktree root — never falling back to `main BASE` and never
//! allowing path traversal (`..`) outside the worktree.

use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use kova_core::WorktreeContextKey;

/// A `File:line[:col]` reference detected inside a plain-text output line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedFileLink {
    /// Full matched token (e.g. `"crates/kova_ui/src/lib.rs:42:10"`).
    pub raw: String,
    /// Extracted file path component before `:line`.
    pub path_text: String,
    /// 1-based line number.
    pub line: usize,
    /// Optional 1-based column number.
    pub column: Option<usize>,
    /// Byte range of the link inside the source line.
    pub byte_range: Range<usize>,
}

/// Validated physical file target scoped to a specific worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFileLink {
    /// Owning `(ProjectId, WorktreeId)` context.
    pub worktree_key: WorktreeContextKey,
    /// Absolute path verified to reside inside the matching physical worktree root.
    pub absolute_path: PathBuf,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number (defaults to `1`).
    pub column: usize,
}

/// Errors returned when validating or routing a [`DetectedFileLink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileLinkError {
    /// The extracted path was empty.
    EmptyPath,
    /// Line number must be `>= 1`.
    InvalidLineNumber,
    /// Path contained `..` traversal components.
    PathTraversalRejected {
        /// Original path text.
        path: String,
    },
    /// Path resolves outside the target physical worktree root.
    OutsideWorktreeRoot {
        /// Original path text.
        path: String,
    },
}

impl std::fmt::Display for FileLinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyPath => f.write_str("file link path is empty"),
            Self::InvalidLineNumber => f.write_str("file link line number must be >= 1"),
            Self::PathTraversalRejected { path } => {
                write!(f, "file link `{path}` contains forbidden `..` traversal")
            }
            Self::OutsideWorktreeRoot { path } => {
                write!(
                    f,
                    "file link `{path}` resolves outside the active physical worktree"
                )
            }
        }
    }
}

impl std::error::Error for FileLinkError {}

/// Scans a plain-text output line for `File:line` and `File:line:col` references.
///
/// Ignores URLs (`http://`, `https://`, `ws://`, `file://`), timestamps (`12:34:56`), and
/// bare host/port pairs (`localhost:8080`, `127.0.0.1:5432`).
#[must_use]
pub fn detect_file_links(line: &str) -> Vec<DetectedFileLink> {
    let mut results = Vec::new();
    let mut offset = 0usize;

    for raw_word in line.split_whitespace() {
        let Some(rel_start) = line[offset..].find(raw_word) else {
            break;
        };
        let word_start = offset + rel_start;
        offset = word_start + raw_word.len();

        let (trimmed, trim_lead) = strip_surrounding_delimiters(raw_word);
        if trimmed.is_empty() || is_url_like(trimmed) {
            continue;
        }
        if let Some((path_text, line_num, col_num)) = parse_file_line_token(trimmed) {
            let start = word_start + trim_lead;
            let end = start + trimmed.len();
            results.push(DetectedFileLink {
                raw: trimmed.to_owned(),
                path_text: path_text.to_owned(),
                line: line_num,
                column: col_num,
                byte_range: start..end,
            });
        }
    }

    results
}

/// Resolves `link` strictly inside `worktree_root` for `worktree_key`.
///
/// # Errors
/// Returns [`FileLinkError`] if the path is empty, has line `0`, contains `..` traversal,
/// or points outside the physical `worktree_root`.
pub fn resolve_file_line_in_worktree(
    worktree_key: &WorktreeContextKey,
    worktree_root: &Path,
    link: &DetectedFileLink,
) -> Result<ResolvedFileLink, FileLinkError> {
    resolve_path_and_line_in_worktree(
        worktree_key,
        worktree_root,
        &link.path_text,
        link.line,
        link.column,
    )
}

/// Resolves a raw `path_text` and 1-based `line`/`column` strictly inside `worktree_root`.
///
/// # Errors
/// Returns [`FileLinkError`] if validation fails or the target escapes `worktree_root`.
pub fn resolve_path_and_line_in_worktree(
    worktree_key: &WorktreeContextKey,
    worktree_root: &Path,
    path_text: &str,
    line: usize,
    column: Option<usize>,
) -> Result<ResolvedFileLink, FileLinkError> {
    let trimmed = path_text.trim();
    if trimmed.is_empty() {
        return Err(FileLinkError::EmptyPath);
    }
    if line == 0 {
        return Err(FileLinkError::InvalidLineNumber);
    }

    let raw_path = Path::new(trimmed);
    for component in raw_path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(FileLinkError::PathTraversalRejected {
                path: trimmed.to_owned(),
            });
        }
    }

    let canonical_root =
        std::fs::canonicalize(worktree_root).unwrap_or_else(|_| normalize_lexical(worktree_root));

    let candidate = if raw_path.is_absolute() {
        normalize_lexical(raw_path)
    } else {
        normalize_lexical(&canonical_root.join(raw_path))
    };

    let resolved = if candidate.exists() {
        std::fs::canonicalize(&candidate).unwrap_or(candidate)
    } else {
        // Also check against non-canonicalized worktree_root for absolute paths on macOS (/var vs /private/var).
        if raw_path.is_absolute()
            && let Ok(stripped) =
                normalize_lexical(raw_path).strip_prefix(normalize_lexical(worktree_root))
        {
            canonical_root.join(stripped)
        } else {
            candidate
        }
    };

    if !resolved.starts_with(&canonical_root) {
        return Err(FileLinkError::OutsideWorktreeRoot {
            path: trimmed.to_owned(),
        });
    }

    Ok(ResolvedFileLink {
        worktree_key: worktree_key.clone(),
        absolute_path: resolved,
        line,
        column: column.unwrap_or(1).max(1),
    })
}

fn strip_surrounding_delimiters(word: &str) -> (&str, usize) {
    let lead_trimmed = word.trim_start_matches(['(', '[', '<', '`', '\'', '"', '{']);
    let lead_bytes = word.len() - lead_trimmed.len();
    let trimmed = lead_trimmed.trim_end_matches([')', ']', '>', '`', '\'', '"', ',', ';', '}']);
    // Strip a trailing colon only if it is not followed by digits (already at end of token).
    let trimmed = trimmed.trim_end_matches(':');
    (trimmed, lead_bytes)
}

fn is_url_like(token: &str) -> bool {
    token.contains("://")
}

fn parse_file_line_token(token: &str) -> Option<(&str, usize, Option<usize>)> {
    // Split from the right on `:`. Support `path:line` and `path:line:col`.
    let (prefix, last) = token.rsplit_once(':')?;
    let last_num = parse_positive_usize(last)?;

    let (path_part, line_num, col_num) = if let Some((path_candidate, mid)) =
        prefix.rsplit_once(':')
        && let Some(mid_num) = parse_positive_usize(mid)
        && looks_like_file_path(path_candidate)
    {
        (path_candidate, mid_num, Some(last_num))
    } else if looks_like_file_path(prefix) {
        (prefix, last_num, None)
    } else {
        return None;
    };

    Some((path_part, line_num, col_num))
}

fn parse_positive_usize(s: &str) -> Option<usize> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val = s.parse::<usize>().ok()?;
    (val >= 1).then_some(val)
}

fn looks_like_file_path(path: &str) -> bool {
    if path.is_empty() || path.eq_ignore_ascii_case("localhost") {
        return false;
    }
    // Reject pure IPv4 addresses like 127.0.0.1:5432.
    if path.split('.').count() == 4 && path.split('.').all(|seg| seg.parse::<u8>().is_ok()) {
        return false;
    }
    // Reject timestamps like 12:34:56 (path would be "12").
    if path.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    // Must contain either a path separator or a file extension with alphabetic characters.
    if path.contains('/') || path.contains('\\') {
        return true;
    }
    if let Some((stem, ext)) = path.rsplit_once('.') {
        return !stem.is_empty()
            && !ext.is_empty()
            && ext.len() <= 12
            && ext.bytes().all(|b| b.is_ascii_alphanumeric());
    }
    false
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use kova_core::{ProjectId, WorktreeId};

    use super::*;

    fn test_key(wt: &str) -> WorktreeContextKey {
        let base = std::env::temp_dir().join(format!("kova-103-fl-ids-{}", std::process::id()));
        let paths = kova_config::KovaPaths::from_roots(
            base.join("cfg"),
            base.join("data"),
            base.join("cache"),
        );
        let proj_dir = base.join("proj-1");
        let wt_dir = base.join(wt);
        drop(std::fs::create_dir_all(&proj_dir));
        drop(std::fs::create_dir_all(&wt_dir));
        if let Ok(paths) = paths
            && let Ok(pid) = ProjectId::from_root(&proj_dir, &paths)
            && let Ok(wid) = WorktreeId::from_root(&wt_dir, &paths)
        {
            return WorktreeContextKey::new(pid, wid);
        }
        unreachable!("temp dir ids should always resolve")
    }

    #[test]
    fn detects_relative_and_column_file_links_and_skips_urls_and_ports() {
        let line = "error at crates/kova_ui/src/lib.rs:42:10 and (src/main.rs:7) see https://example.com:443/a or localhost:8080 or 127.0.0.1:5432 at 12:34:56";
        let links = detect_file_links(line);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].path_text, "crates/kova_ui/src/lib.rs");
        assert_eq!(links[0].line, 42);
        assert_eq!(links[0].column, Some(10));
        assert_eq!(links[1].path_text, "src/main.rs");
        assert_eq!(links[1].line, 7);
        assert_eq!(links[1].column, None);
    }

    #[test]
    fn resolves_link_in_matching_physical_worktree_and_rejects_escape() {
        let base =
            std::env::temp_dir().join(format!("kova-103-file-link-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let main_wt = base.join("main");
        let task_wt = base.join("task-a");
        assert!(std::fs::create_dir_all(main_wt.join("src")).is_ok());
        assert!(std::fs::create_dir_all(task_wt.join("src")).is_ok());
        let task_file = task_wt.join("src/App.java");
        let main_file = main_wt.join("src/App.java");
        assert!(std::fs::write(&task_file, "class App {}\n").is_ok());
        assert!(std::fs::write(&main_file, "class App {}\n").is_ok());

        let key = test_key("wt-task-a");
        let links = detect_file_links("at src/App.java:18:5");
        assert_eq!(links.len(), 1);
        let resolved = resolve_file_line_in_worktree(&key, &task_wt, &links[0]);
        assert!(resolved.is_ok());
        if let Ok(target) = resolved {
            let canonical_task_file = std::fs::canonicalize(&task_file).unwrap_or(task_file);
            assert_eq!(target.absolute_path, canonical_task_file);
            assert_eq!(target.line, 18);
            assert_eq!(target.column, 5);
            assert_eq!(target.worktree_key, key);
        }

        // Reject path traversal escaping the physical worktree.
        let traversal =
            resolve_path_and_line_in_worktree(&key, &task_wt, "../main/src/App.java", 1, None);
        assert!(matches!(
            traversal,
            Err(FileLinkError::PathTraversalRejected { .. })
        ));

        // Reject absolute path pointing into a different physical worktree (main BASE).
        let main_path_str = main_file.to_string_lossy().into_owned();
        let outside = resolve_path_and_line_in_worktree(&key, &task_wt, &main_path_str, 1, None);
        assert!(matches!(
            outside,
            Err(FileLinkError::OutsideWorktreeRoot { .. })
        ));
        drop(std::fs::remove_dir_all(&base));
    }
}
