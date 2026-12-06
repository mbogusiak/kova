//! Per-worktree editor context identity contract (`KOVA-099`).
//!
//! Layers document and tab identity on top of KOVA-092's [`ProjectId`], [`WorktreeId`], and
//! [`ActiveWorkspaceContext`] without reimplementing identity derivation or atomic workspace
//! activation. Both regular file tabs and SQL console tabs (opened by `KOVA-109`) share this
//! context identity contract.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::workspace::{ActiveWorkspaceContext, ProjectId, WorktreeId};

/// Stable `(ProjectId, WorktreeId)` pair scoping editor tabs, dirty buffers, and run state.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WorktreeContextKey {
    /// Owning project identity from `KOVA-092`.
    pub project_id: ProjectId,
    /// Owning physical worktree identity from `KOVA-092`.
    pub worktree_id: WorktreeId,
}

impl WorktreeContextKey {
    /// Creates a context key from an existing [`ProjectId`] and [`WorktreeId`].
    #[must_use]
    pub const fn new(project_id: ProjectId, worktree_id: WorktreeId) -> Self {
        Self {
            project_id,
            worktree_id,
        }
    }

    /// Derives the context key from an active workspace selection produced by `WorkspaceContexts`.
    #[must_use]
    pub fn from_active(active: &ActiveWorkspaceContext) -> Self {
        Self {
            project_id: active.project_id.clone(),
            worktree_id: active.worktree_id.clone(),
        }
    }
}

impl From<&ActiveWorkspaceContext> for WorktreeContextKey {
    fn from(active: &ActiveWorkspaceContext) -> Self {
        Self::from_active(active)
    }
}

/// Kind of editor tab participating in per-worktree tab isolation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub enum EditorTabKind {
    /// Standard source or text file tab.
    #[default]
    File,
    /// SQL query console tab (uses the same worktree context contract when opened by `KOVA-109`).
    SqlConsole,
}

/// Context-scoped identity of an open editor document.
///
/// Identical relative paths (for example `src/Main.java`) in two different worktrees carry
/// different [`WorktreeContextKey`]s and therefore remain distinct documents.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EditorDocumentKey {
    /// Owning project/worktree context.
    pub context: WorktreeContextKey,
    /// Tab kind (file or SQL console).
    pub kind: EditorTabKind,
    /// Worktree-relative file path or virtual console path (`kova-console://...`).
    pub path: PathBuf,
}

impl EditorDocumentKey {
    /// Creates a context-scoped key for a file document inside `context`.
    #[must_use]
    pub fn file(context: WorktreeContextKey, path: impl Into<PathBuf>) -> Self {
        Self {
            context,
            kind: EditorTabKind::File,
            path: path.into(),
        }
    }

    /// Creates a context-scoped key for a SQL console tab inside `context` (`KOVA-109` contract).
    #[must_use]
    pub fn sql_console(context: WorktreeContextKey, virtual_path: impl Into<PathBuf>) -> Self {
        Self {
            context,
            kind: EditorTabKind::SqlConsole,
            path: virtual_path.into(),
        }
    }

    /// Returns `true` when this key identifies a SQL console tab.
    #[must_use]
    pub const fn is_sql_console(&self) -> bool {
        matches!(self.kind, EditorTabKind::SqlConsole)
    }

    /// Returns the document's worktree-relative or virtual path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Active view mode for an editor document (`Code` vs `Diff` toggle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum EditorDocumentMode {
    /// Standard code editor view.
    #[default]
    Code,
    /// Inline/side-by-side Git diff view for the active document.
    Diff,
}

impl EditorDocumentMode {
    /// All modes in canonical display order.
    pub const ALL: [Self; 2] = [Self::Code, Self::Diff];

    /// Flips between [`Self::Code`] and [`Self::Diff`].
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Code => Self::Diff,
            Self::Diff => Self::Code,
        }
    }

    /// Human-readable label shown in the tab-bar segmented toggle.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Code => "Code",
            Self::Diff => "Diff",
        }
    }
}

/// Saved caret and viewport scroll position for a document inside a worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CursorScrollState {
    /// Zero-based cursor line index.
    pub cursor_line: usize,
    /// Zero-based cursor column offset.
    pub cursor_column: usize,
    /// Zero-based top visible viewport line.
    pub scroll_top_line: usize,
}

impl CursorScrollState {
    /// Creates a new [`CursorScrollState`].
    #[must_use]
    pub const fn new(cursor_line: usize, cursor_column: usize, scroll_top_line: usize) -> Self {
        Self {
            cursor_line,
            cursor_column,
            scroll_top_line,
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "unit tests assert context identity invariants on temporary worktree roots"
)]
mod tests {
    use std::path::PathBuf;

    use kova_config::KovaPaths;
    use tempfile::TempDir;

    use super::{
        CursorScrollState, EditorDocumentKey, EditorDocumentMode, EditorTabKind, WorktreeContextKey,
    };
    use crate::project::WorkspaceContexts;

    fn isolated_paths(temp: &TempDir) -> KovaPaths {
        KovaPaths::from_roots(
            temp.path().join("config"),
            temp.path().join("data"),
            temp.path().join("cache"),
        )
        .expect("isolated Kova paths")
    }

    #[test]
    fn identical_relative_paths_in_different_worktrees_have_distinct_keys() {
        let temp = TempDir::new().expect("temp dir");
        let paths = isolated_paths(&temp);
        let main_root = temp.path().join("repo-main");
        let feat_root = temp.path().join("repo-feat");
        std::fs::create_dir_all(&main_root).expect("main root");
        std::fs::create_dir_all(&feat_root).expect("feat root");

        let mut contexts = WorkspaceContexts::default();
        let project_id = contexts
            .open_project(&main_root, &paths)
            .expect("open main");
        let main_wt = contexts.projects[&project_id]
            .worktrees
            .keys()
            .next()
            .expect("main wt")
            .clone();
        let feat_wt = contexts
            .register_worktree(&project_id, &feat_root, &paths)
            .expect("register feat wt");

        let active_a = contexts
            .activate(&paths, &project_id, &main_wt)
            .expect("activate main")
            .clone();
        let active_b = contexts
            .activate(&paths, &project_id, &feat_wt)
            .expect("activate feat")
            .clone();

        let key_a = EditorDocumentKey::file(WorktreeContextKey::from(&active_a), "src/Main.java");
        let key_b = EditorDocumentKey::file(WorktreeContextKey::from(&active_b), "src/Main.java");

        assert_eq!(key_a.path(), key_b.path());
        assert_ne!(key_a, key_b);
        assert_eq!(key_a.kind, EditorTabKind::File);
        assert!(!key_a.is_sql_console());

        let sql_a = EditorDocumentKey::sql_console(
            WorktreeContextKey::from(&active_a),
            "kova-console://pg-orders/console-1.sql",
        );
        let sql_b = EditorDocumentKey::sql_console(
            WorktreeContextKey::from(&active_b),
            "kova-console://pg-orders/console-1.sql",
        );
        assert!(sql_a.is_sql_console());
        assert_ne!(sql_a, sql_b);
    }

    #[test]
    fn document_mode_toggle_and_cursor_scroll_roundtrip() {
        assert_eq!(EditorDocumentMode::Code.label(), "Code");
        assert_eq!(EditorDocumentMode::Diff.label(), "Diff");
        assert_eq!(EditorDocumentMode::Code.toggle(), EditorDocumentMode::Diff);
        assert_eq!(EditorDocumentMode::Diff.toggle(), EditorDocumentMode::Code);

        let pos = CursorScrollState::new(42, 7, 15);
        assert_eq!(pos.cursor_line, 42);
        assert_eq!(pos.cursor_column, 7);
        assert_eq!(pos.scroll_top_line, 15);
        assert_eq!(PathBuf::from("a.java"), PathBuf::from("a.java"));
    }
}
