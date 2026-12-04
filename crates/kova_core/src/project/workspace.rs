//! Stable project/worktree identity and atomic active-context selection.
//!
//! The model stores physical worktree roots and their persisted workspace sessions without
//! depending on UI state. Editor-tab presentation and restoration remain owned by the UI layer.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use kova_config::KovaPaths;
use serde::{Deserialize, Serialize};

use super::session::{WorkspaceSession, load_workspace_session_or_default};
use super::{ProjectError, ProjectMetadata, ensure_canonical_dir};

/// Schema version for the persisted multi-project/worktree context registry.
pub const WORKSPACE_CONTEXTS_SCHEMA_VERSION: u32 = 1;

const WORKSPACE_CONTEXTS_FILE: &str = "workspace_contexts.json";

/// Stable identity derived from a project's canonical physical root.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectId(String);

impl ProjectId {
    /// Returns the stable identity for the canonical project root.
    ///
    /// # Errors
    ///
    /// Returns a project/path error if `root` cannot be resolved as a directory.
    pub fn from_root(root: &Path, paths: &KovaPaths) -> Result<Self, ProjectError> {
        let canonical_root = ensure_canonical_dir(root)?;
        Ok(Self(paths.workspace_hash(&canonical_root)?))
    }

    /// Returns the stable textual identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Stable identity derived from a worktree's canonical physical root.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorktreeId(String);

impl WorktreeId {
    /// Returns the stable identity for the canonical worktree root.
    ///
    /// # Errors
    ///
    /// Returns a project/path error if `root` cannot be resolved as a directory.
    pub fn from_root(root: &Path, paths: &KovaPaths) -> Result<Self, ProjectError> {
        let canonical_root = ensure_canonical_dir(root)?;
        Ok(Self(paths.workspace_hash(&canonical_root)?))
    }

    /// Returns the stable textual identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorktreeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A physical worktree and the workspace session associated with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeWorkspace {
    /// Stable identity derived from [`Self::root`].
    pub id: WorktreeId,
    /// Canonical physical checkout root.
    pub root: PathBuf,
    /// Persisted session state for this worktree.
    pub session: WorkspaceSession,
    /// Diagnostic retained when migration had to fall back from an invalid legacy session.
    pub session_warning: Option<String>,
}

/// A project identity and its registered physical worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectWorkspace {
    /// Stable identity derived from [`Self::root`].
    pub id: ProjectId,
    /// Canonical project root, normally the main checkout.
    pub root: PathBuf,
    /// Worktrees keyed by stable physical-root identity.
    pub worktrees: BTreeMap<WorktreeId, WorktreeWorkspace>,
}

impl ProjectWorkspace {
    /// Opens a project and migrates its existing single-root `WorkspaceSession` into its
    /// canonical main worktree entry.
    ///
    /// The legacy session file is left intact. Its complete value is copied into the in-memory
    /// project context and can then be persisted with [`save_workspace_contexts`].
    ///
    /// # Errors
    ///
    /// Returns path, metadata, or session-loading errors.
    pub fn open(root: &Path, paths: &KovaPaths) -> Result<Self, ProjectError> {
        let metadata = ProjectMetadata::inspect(root, paths)?;
        let (session, warning) = load_workspace_session_or_default(paths, &metadata);
        let mut project = Self::from_legacy_session(&metadata.root, session, paths)?;
        if let Some(main_worktree) = project.worktrees.values_mut().next() {
            main_worktree.session_warning = warning;
        }
        Ok(project)
    }

    /// Creates a project context from a legacy single-workspace session.
    ///
    /// The session's project root becomes both the project root and initial main worktree root,
    /// preserving its tabs, layout, recents and other persisted fields without transformation.
    ///
    /// # Errors
    ///
    /// Returns a path error if the session root is not an existing directory.
    pub fn from_legacy_session(
        project_root: &Path,
        session: WorkspaceSession,
        paths: &KovaPaths,
    ) -> Result<Self, ProjectError> {
        let root = ensure_canonical_dir(project_root)?;
        let session_root = ensure_canonical_dir(&session.project_root)?;
        if root != session_root {
            return Err(invalid_context(format!(
                "legacy session root `{}` does not match project root `{}`",
                session_root.display(),
                root.display()
            )));
        }

        let project_id = ProjectId::from_root(&root, paths)?;
        let worktree_id = WorktreeId::from_root(&root, paths)?;
        let worktree = WorktreeWorkspace {
            id: worktree_id.clone(),
            root: root.clone(),
            session,
            session_warning: None,
        };
        let mut worktrees = BTreeMap::new();
        worktrees.insert(worktree_id, worktree);

        Ok(Self {
            id: project_id,
            root,
            worktrees,
        })
    }

    /// Registers another existing physical worktree, loading its legacy session when available.
    ///
    /// The operation rejects an already registered root and does not change this project on
    /// failure. Git worktree creation/removal is intentionally outside this model.
    ///
    /// # Errors
    ///
    /// Returns a path/session error or an invalid-context error for a duplicate root.
    pub fn register_worktree(
        &mut self,
        root: &Path,
        paths: &KovaPaths,
    ) -> Result<WorktreeId, ProjectError> {
        let canonical_root = ensure_canonical_dir(root)?;
        let id = WorktreeId::from_root(&canonical_root, paths)?;
        if self.worktrees.contains_key(&id) {
            return Err(invalid_context(format!(
                "worktree root `{}` is already registered",
                canonical_root.display()
            )));
        }

        let metadata = ProjectMetadata::inspect(&canonical_root, paths)?;
        let (session, warning) = load_workspace_session_or_default(paths, &metadata);
        self.worktrees.insert(
            id.clone(),
            WorktreeWorkspace {
                id: id.clone(),
                root: canonical_root,
                session,
                session_warning: warning,
            },
        );
        Ok(id)
    }

    /// Finds the registered worktree whose canonical root contains `path`.
    ///
    /// When roots are nested, the most specific (deepest) physical root wins.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::Io`] when `path` cannot be canonicalized.
    pub fn worktree_for_path(
        &self,
        path: &Path,
    ) -> Result<Option<&WorktreeWorkspace>, ProjectError> {
        let canonical_path = std::fs::canonicalize(path).map_err(|error| ProjectError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
        Ok(self
            .worktrees
            .values()
            .filter(|worktree| canonical_path.starts_with(&worktree.root))
            .max_by_key(|worktree| worktree.root.components().count()))
    }
}

/// Complete active project/worktree identity selected by [`WorkspaceContexts::activate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWorkspaceContext {
    /// Active project identity.
    pub project_id: ProjectId,
    /// Active worktree identity.
    pub worktree_id: WorktreeId,
    /// Canonical root of the active project.
    pub project_root: PathBuf,
    /// Canonical root of the active worktree.
    pub worktree_root: PathBuf,
}

/// Persistable, headless registry for project/worktree ownership and active-context switching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceContexts {
    /// Schema version for this context registry.
    pub schema_version: u32,
    /// Projects keyed by stable identity.
    pub projects: BTreeMap<ProjectId, ProjectWorkspace>,
    /// Last completely activated context, if any.
    pub active: Option<ActiveWorkspaceContext>,
}

impl Default for WorkspaceContexts {
    fn default() -> Self {
        Self {
            schema_version: WORKSPACE_CONTEXTS_SCHEMA_VERSION,
            projects: BTreeMap::new(),
            active: None,
        }
    }
}

impl WorkspaceContexts {
    /// Loads a project, migrating its legacy session to a main-worktree entry, and registers it.
    ///
    /// An already-registered canonical project root returns its existing identity unchanged.
    ///
    /// # Errors
    ///
    /// Returns metadata or session-loading errors.
    pub fn open_project(
        &mut self,
        root: &Path,
        paths: &KovaPaths,
    ) -> Result<ProjectId, ProjectError> {
        let project = ProjectWorkspace::open(root, paths)?;
        if let Some(existing) = self.projects.get(&project.id) {
            if existing.root == project.root {
                return Ok(existing.id.clone());
            }
            return Err(invalid_context(format!(
                "project identity collision for `{}`",
                project.id
            )));
        }
        if self.projects.values().any(|existing| {
            existing
                .worktrees
                .values()
                .any(|worktree| worktree.root == project.root)
        }) {
            return Err(invalid_context(format!(
                "project root `{}` is already registered as a worktree",
                project.root.display()
            )));
        }
        let id = project.id.clone();
        self.projects.insert(id.clone(), project);
        Ok(id)
    }

    /// Registers a prepared project context without replacing existing state.
    ///
    /// # Errors
    ///
    /// Returns an invalid-context error when its identity or canonical root is already present.
    pub fn register_project(&mut self, project: ProjectWorkspace) -> Result<(), ProjectError> {
        if let Some(existing) = self.projects.get(&project.id) {
            return Err(invalid_context(format!(
                "project root `{}` is already registered as `{}`",
                existing.root.display(),
                existing.id
            )));
        }
        if self.projects.values().any(|existing| {
            existing.root == project.root
                || existing
                    .worktrees
                    .values()
                    .any(|worktree| worktree.root == project.root)
                || project
                    .worktrees
                    .values()
                    .any(|worktree| worktree.root == existing.root)
                || project.worktrees.values().any(|new_worktree| {
                    existing
                        .worktrees
                        .values()
                        .any(|old_worktree| old_worktree.root == new_worktree.root)
                })
        }) {
            return Err(invalid_context(format!(
                "project root `{}` is already registered",
                project.root.display()
            )));
        }
        self.projects.insert(project.id.clone(), project);
        Ok(())
    }

    /// Registers a physical worktree under `project_id`.
    ///
    /// # Errors
    ///
    /// Returns a path/session error or an invalid-context error if the project is unknown.
    pub fn register_worktree(
        &mut self,
        project_id: &ProjectId,
        root: &Path,
        paths: &KovaPaths,
    ) -> Result<WorktreeId, ProjectError> {
        let canonical_root = ensure_canonical_dir(root)?;
        if self.projects.values().any(|project| {
            project
                .worktrees
                .values()
                .any(|worktree| worktree.root == canonical_root)
        }) {
            return Err(invalid_context(format!(
                "worktree root `{}` is already registered",
                canonical_root.display()
            )));
        }
        let Some(project) = self.projects.get_mut(project_id) else {
            return Err(invalid_context(format!(
                "project `{project_id}` is not registered"
            )));
        };
        project.register_worktree(&canonical_root, paths)
    }

    /// Atomically selects a registered project/worktree pair.
    ///
    /// The complete next identity is built and validated before replacing [`Self::active`]. Any
    /// error leaves the previous active context unchanged.
    ///
    /// # Errors
    ///
    /// Returns an invalid-context error if the project or worktree is not registered.
    pub fn activate(
        &mut self,
        project_id: &ProjectId,
        worktree_id: &WorktreeId,
    ) -> Result<&ActiveWorkspaceContext, ProjectError> {
        let project = self
            .projects
            .get(project_id)
            .ok_or_else(|| invalid_context(format!("project `{project_id}` is not registered")))?;
        let worktree = project.worktrees.get(worktree_id).ok_or_else(|| {
            invalid_context(format!(
                "worktree `{worktree_id}` is not registered in project `{project_id}`"
            ))
        })?;
        let next = ActiveWorkspaceContext {
            project_id: project.id.clone(),
            worktree_id: worktree.id.clone(),
            project_root: project.root.clone(),
            worktree_root: worktree.root.clone(),
        };

        self.active = Some(next);
        // The assignment above guarantees Some; retain a direct reference without a panic.
        self.active
            .as_ref()
            .ok_or_else(|| invalid_context("active context assignment failed".to_owned()))
    }

    /// Returns the active worktree's persisted session, if a context is active.
    #[must_use]
    pub fn active_session(&self) -> Option<&WorkspaceSession> {
        let active = self.active.as_ref()?;
        self.projects
            .get(&active.project_id)?
            .worktrees
            .get(&active.worktree_id)
            .map(|worktree| &worktree.session)
    }

    /// Maps a physical path to the most specific registered project/worktree pair.
    ///
    /// The input is canonicalized before comparing roots, so symlink aliases resolve to the
    /// physical checkout that owns the path.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::Io`] when `path` cannot be canonicalized.
    pub fn worktree_for_path(
        &self,
        path: &Path,
    ) -> Result<Option<(&ProjectWorkspace, &WorktreeWorkspace)>, ProjectError> {
        let canonical_path = std::fs::canonicalize(path).map_err(|error| ProjectError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
        Ok(self
            .projects
            .values()
            .flat_map(|project| {
                project
                    .worktrees
                    .values()
                    .filter(|worktree| canonical_path.starts_with(&worktree.root))
                    .map(move |worktree| (project, worktree))
            })
            .max_by_key(|(_, worktree)| worktree.root.components().count()))
    }

    /// Persists the complete registry atomically under Kova's cache directory.
    ///
    /// # Errors
    ///
    /// Returns an I/O or serialization error.
    pub fn save(&self, paths: &KovaPaths) -> Result<PathBuf, ProjectError> {
        save_workspace_contexts(paths, self)
    }
}

/// Loads the persisted project/worktree context registry, if it exists.
///
/// # Errors
///
/// Returns [`ProjectError::Io`], [`ProjectError::CorruptedSession`] or
/// [`ProjectError::UnsupportedSessionVersion`] for invalid persisted data.
pub fn load_workspace_contexts(
    paths: &KovaPaths,
) -> Result<Option<WorkspaceContexts>, ProjectError> {
    let path = paths.cache_dir().join(WORKSPACE_CONTEXTS_FILE);
    let Some(contexts) = super::session::read_json_optional::<WorkspaceContexts>(&path)? else {
        return Ok(None);
    };
    if contexts.schema_version != WORKSPACE_CONTEXTS_SCHEMA_VERSION {
        return Err(ProjectError::UnsupportedSessionVersion {
            path,
            version: contexts.schema_version,
        });
    }
    Ok(Some(contexts))
}

/// Atomically saves the project/worktree context registry under Kova's cache directory.
///
/// # Errors
///
/// Returns an I/O or serialization error.
pub fn save_workspace_contexts(
    paths: &KovaPaths,
    contexts: &WorkspaceContexts,
) -> Result<PathBuf, ProjectError> {
    let dir = paths.cache_dir();
    std::fs::create_dir_all(dir).map_err(|error| ProjectError::Io {
        path: dir.to_path_buf(),
        message: error.to_string(),
    })?;
    super::session::write_json_atomic(dir, WORKSPACE_CONTEXTS_FILE, "workspace-contexts", contexts)
}

fn invalid_context(message: String) -> ProjectError {
    ProjectError::InvalidWorkspaceContext { message }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "workspace model tests assert identity, migration and atomic selection"
)]
mod tests {
    use std::path::{Path, PathBuf};

    use kova_config::KovaPaths;
    use tempfile::TempDir;

    use super::{
        ProjectId, ProjectWorkspace, WorkspaceContexts, WorktreeId, load_workspace_contexts,
    };
    use crate::project::{
        OpenTabState, ProjectError, WorkspaceSession, load_workspace_session_or_default,
    };

    fn paths(temp: &TempDir) -> KovaPaths {
        KovaPaths::from_roots(
            temp.path().join("config"),
            temp.path().join("data"),
            temp.path().join("cache"),
        )
        .expect("temporary Kova paths are absolute")
    }

    fn add_project(contexts: &mut WorkspaceContexts, root: &Path, paths: &KovaPaths) -> ProjectId {
        contexts.open_project(root, paths).expect("open project")
    }

    #[test]
    fn identities_are_stable_for_canonical_roots_and_distinct_for_worktrees() {
        let temp = TempDir::new().expect("temporary directory");
        let root = temp.path().join("main");
        let wt = temp.path().join("feature");
        std::fs::create_dir_all(&root).expect("main root");
        std::fs::create_dir_all(&wt).expect("feature root");
        let paths = paths(&temp);

        assert_eq!(
            ProjectId::from_root(&root, &paths).expect("project id"),
            ProjectId::from_root(&root, &paths).expect("stable project id")
        );
        let main_id = WorktreeId::from_root(&root, &paths).expect("main id");
        let feature_id = WorktreeId::from_root(&wt, &paths).expect("feature id");
        assert_ne!(main_id, feature_id);
    }

    #[test]
    fn legacy_session_is_preserved_in_main_worktree_and_roundtrips() {
        let temp = TempDir::new().expect("temporary directory");
        let project_root = temp.path().join("project");
        std::fs::create_dir_all(project_root.join("src")).expect("src dir");
        std::fs::write(project_root.join("src/Main.rs"), "fn main() {}").expect("source file");
        let paths = paths(&temp);
        let metadata = crate::project::ProjectMetadata::inspect(&project_root, &paths)
            .expect("project metadata");
        let mut legacy = WorkspaceSession::new(&metadata);
        legacy.open_or_focus_tab(OpenTabState {
            rel_path: PathBuf::from("src/Main.rs"),
            cursor_line: 17,
            cursor_column: 5,
            scroll_top_line: 9,
            pinned: true,
        });
        legacy.layout.bottom_panel_visible = true;
        crate::project::save_workspace_session(&paths, &legacy).expect("save legacy session");

        let mut contexts = WorkspaceContexts::default();
        let project_id = add_project(&mut contexts, &project_root, &paths);
        let project = contexts
            .projects
            .get(&project_id)
            .expect("registered project");
        let main = project.worktrees.values().next().expect("main worktree");
        assert!(main.session_warning.is_none());
        assert_eq!(main.session, legacy);

        contexts.save(&paths).expect("save migrated contexts");
        let restored = load_workspace_contexts(&paths)
            .expect("load context registry")
            .expect("registry exists");
        let restored_main = restored.projects[&project_id]
            .worktrees
            .values()
            .next()
            .expect("main worktree");
        assert_eq!(restored_main.session, legacy);
        assert_eq!(
            load_workspace_session_or_default(&paths, &metadata).0,
            legacy,
            "legacy session remains available after migration"
        );
    }

    #[test]
    fn activation_switches_projects_and_worktrees_and_failed_switch_preserves_context() {
        let temp = TempDir::new().expect("temporary directory");
        let paths = paths(&temp);
        let project_a = temp.path().join("project-a");
        let project_b = temp.path().join("project-b");
        let wt_a2 = temp.path().join("project-a-feature");
        std::fs::create_dir_all(&project_a).expect("project a");
        std::fs::create_dir_all(&project_b).expect("project b");
        std::fs::create_dir_all(&wt_a2).expect("project a feature");

        let mut contexts = WorkspaceContexts::default();
        let a_id = add_project(&mut contexts, &project_a, &paths);
        let b_id = add_project(&mut contexts, &project_b, &paths);
        let a_main = contexts.projects[&a_id]
            .worktrees
            .keys()
            .next()
            .expect("main worktree")
            .clone();
        let a_feature = contexts
            .register_worktree(&a_id, &wt_a2, &paths)
            .expect("register second worktree");
        let b_main = contexts.projects[&b_id]
            .worktrees
            .keys()
            .next()
            .expect("project b main")
            .clone();
        assert!(
            contexts
                .register_worktree(&a_id, &project_b, &paths)
                .is_err()
        );
        assert_eq!(contexts.projects[&a_id].worktrees.len(), 2);

        let initial = contexts
            .activate(&a_id, &a_main)
            .expect("activate project a main")
            .clone();
        assert_eq!(
            initial.worktree_root,
            project_a.canonicalize().expect("canonical a")
        );
        contexts
            .activate(&a_id, &a_feature)
            .expect("activate project a feature");
        assert_eq!(
            contexts.active.as_ref().expect("active").worktree_id,
            a_feature
        );
        contexts
            .activate(&b_id, &b_main)
            .expect("activate project b");

        let before_failure = contexts.active.clone();
        assert!(matches!(
            contexts.activate(&a_id, &b_main),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));
        assert_eq!(contexts.active, before_failure);
    }

    #[test]
    fn canonical_path_maps_to_most_specific_worktree_root() {
        let temp = TempDir::new().expect("temporary directory");
        let paths = paths(&temp);
        let project_root = temp.path().join("repo");
        let nested_wt = project_root.join("nested-worktree");
        std::fs::create_dir_all(&nested_wt).expect("nested worktree");
        let source = nested_wt.join("src");
        std::fs::create_dir_all(&source).expect("source directory");
        let mut project = ProjectWorkspace::open(&project_root, &paths).expect("open project");
        let nested_id = project
            .register_worktree(&nested_wt, &paths)
            .expect("register nested worktree");

        let matched = project
            .worktree_for_path(&source)
            .expect("resolve source path")
            .expect("matching worktree");
        assert_eq!(matched.id, nested_id);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_alias_maps_to_the_canonical_physical_worktree() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("temporary directory");
        let paths = paths(&temp);
        let root = temp.path().join("repo");
        let alias = temp.path().join("repo-alias");
        std::fs::create_dir_all(root.join("src")).expect("project source");
        std::fs::write(root.join("src/main.rs"), "fn main() {}").expect("source file");
        symlink(&root, &alias).expect("project symlink");

        let mut contexts = WorkspaceContexts::default();
        let project_id = contexts.open_project(&root, &paths).expect("open project");
        let project = contexts.projects.get(&project_id).expect("project context");
        let worktree_id = project
            .worktrees
            .keys()
            .next()
            .expect("main worktree")
            .clone();
        assert_eq!(
            ProjectId::from_root(&root, &paths).expect("canonical project id"),
            ProjectId::from_root(&alias, &paths).expect("symlink project id")
        );

        let (_, worktree) = contexts
            .worktree_for_path(&alias.join("src/main.rs"))
            .expect("canonicalize alias path")
            .expect("path maps to a worktree");
        assert_eq!(worktree.id, worktree_id);
        assert_eq!(worktree.root, root.canonicalize().expect("canonical root"));
    }
}
