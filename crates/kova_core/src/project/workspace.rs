//! Stable project/worktree identity and atomic active-context selection.
//!
//! The model stores physical worktree roots and their persisted workspace sessions without
//! depending on UI state. Editor-tab presentation and restoration remain owned by the UI layer.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use kova_config::{
    KovaPaths, ProcessBoundaryError, WorktreePathBoundary, worktree_port, worktree_port_offset,
};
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

    /// Returns a deterministic non-zero port offset in `1..=999` for this worktree.
    #[must_use]
    pub fn port_offset(&self) -> u16 {
        worktree_port_offset(&self.0)
    }

    /// Returns `base_port + self.port_offset()` if it fits in a TCP port.
    #[must_use]
    pub fn port(&self, base_port: u16) -> Option<u16> {
        worktree_port(base_port, &self.0)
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

    /// Returns a deterministic non-zero port offset in `1..=999` for this worktree.
    #[must_use]
    pub fn port_offset(&self) -> u16 {
        worktree_port_offset(&self.0)
    }

    /// Returns `base_port + self.port_offset()` if it fits in a TCP port.
    #[must_use]
    pub fn port(&self, base_port: u16) -> Option<u16> {
        worktree_port(base_port, &self.0)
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

impl WorktreeWorkspace {
    /// Constructs a canonical filesystem boundary rooted at this worktree plus optional
    /// explicitly allowlisted external symlink roots.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessBoundaryError::InvalidRoot`] if the worktree root or an allowlisted root
    /// is not an existing directory.
    pub fn path_boundary(
        &self,
        allowed_symlink_roots: &[PathBuf],
    ) -> Result<WorktreePathBoundary, ProcessBoundaryError> {
        WorktreePathBoundary::new(&self.root, allowed_symlink_roots)
    }

    /// Returns the deterministic non-zero port offset in `1..=999` for this worktree.
    #[must_use]
    pub fn port_offset(&self) -> u16 {
        self.id.port_offset()
    }

    /// Returns `base_port + self.port_offset()` if it fits in a TCP port.
    #[must_use]
    pub fn port(&self, base_port: u16) -> Option<u16> {
        self.id.port(base_port)
    }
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
        validate_project(self, &self.id, paths, &mut BTreeSet::new())?;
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

    /// Returns the `main BASE` worktree entry (whose canonical root matches [`Self::root`]).
    #[must_use]
    pub fn main_worktree(&self) -> Option<&WorktreeWorkspace> {
        self.worktrees
            .values()
            .find(|worktree| worktree.root == self.root)
    }

    /// Returns the stable [`WorktreeId`] of this project's `main BASE` worktree.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::InvalidWorkspaceContext`] when the project has no entry matching
    /// its main root.
    pub fn main_worktree_id(&self) -> Result<WorktreeId, ProjectError> {
        self.main_worktree()
            .map(|worktree| worktree.id.clone())
            .ok_or_else(|| {
                invalid_context(format!(
                    "project `{}` has no worktree for its main root",
                    self.id
                ))
            })
    }

    /// Returns `true` when `id` refers to this project's non-removable `main BASE` worktree.
    #[must_use]
    pub fn is_main_worktree(&self, id: &WorktreeId) -> bool {
        self.worktrees
            .get(id)
            .is_some_and(|worktree| worktree.root == self.root)
    }

    /// Unregisters a linked worktree from this project.
    ///
    /// The `main BASE` worktree can never be unregistered. On failure, this project is left
    /// unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::InvalidWorkspaceContext`] when `id` is not registered or refers
    /// to the `main BASE` worktree.
    pub fn unregister_worktree(
        &mut self,
        id: &WorktreeId,
    ) -> Result<WorktreeWorkspace, ProjectError> {
        if !self.worktrees.contains_key(id) {
            return Err(invalid_context(format!(
                "worktree `{id}` is not registered in project `{}`",
                self.id
            )));
        }
        if self.is_main_worktree(id) {
            return Err(invalid_context(format!(
                "cannot unregister main BASE worktree `{id}` from project `{}`",
                self.id
            )));
        }
        self.worktrees.remove(id).ok_or_else(|| {
            invalid_context(format!(
                "worktree `{id}` is not registered in project `{}`",
                self.id
            ))
        })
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
        paths: &KovaPaths,
    ) -> Result<Option<&WorktreeWorkspace>, ProjectError> {
        validate_project(self, &self.id, paths, &mut BTreeSet::new())?;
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
        self.validate(paths)?;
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
        self.register_project(project, paths)?;
        Ok(id)
    }

    /// Registers a prepared project context without replacing existing state.
    ///
    /// Validates the project ID, worktree map keys, session roots and canonical paths before
    /// insertion; it also rejects roots already owned elsewhere in the registry.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::InvalidWorkspaceContext`] when any identity/root relationship is
    /// inconsistent or duplicated.
    pub fn register_project(
        &mut self,
        project: ProjectWorkspace,
        paths: &KovaPaths,
    ) -> Result<(), ProjectError> {
        self.validate(paths)?;
        if let Some(existing) = self.projects.get(&project.id) {
            return Err(invalid_context(format!(
                "project root `{}` is already registered as `{}`",
                existing.root.display(),
                existing.id
            )));
        }
        let mut roots = self
            .projects
            .values()
            .flat_map(|existing| existing.worktrees.values())
            .map(|worktree| worktree.root.clone())
            .collect::<BTreeSet<_>>();
        validate_project(&project, &project.id, paths, &mut roots)?;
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
        self.validate(paths)?;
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

    /// Unregisters a linked worktree from `project_id`.
    ///
    /// Always refuses to remove the project's `main BASE` worktree. If the removed worktree was
    /// [`Self::active`], the active context atomically falls back to the project's `main BASE`
    /// worktree. Any validation failure rolls back the in-memory state so nothing is partially
    /// mutated.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::InvalidWorkspaceContext`] when the project or worktree is
    /// unknown, when `worktree_id` is the `main BASE` worktree, or when the remaining registry
    /// fails validation.
    pub fn unregister_worktree(
        &mut self,
        project_id: &ProjectId,
        worktree_id: &WorktreeId,
        paths: &KovaPaths,
    ) -> Result<WorktreeWorkspace, ProjectError> {
        let (main_id, project_root, main_root) = {
            let project = self.projects.get(project_id).ok_or_else(|| {
                invalid_context(format!("project `{project_id}` is not registered"))
            })?;
            if !project.worktrees.contains_key(worktree_id) {
                return Err(invalid_context(format!(
                    "worktree `{worktree_id}` is not registered in project `{project_id}`"
                )));
            }
            if project.is_main_worktree(worktree_id) {
                return Err(invalid_context(format!(
                    "cannot unregister main BASE worktree `{worktree_id}` from project `{project_id}`"
                )));
            }
            let main = project.main_worktree().ok_or_else(|| {
                invalid_context(format!(
                    "project `{project_id}` has no worktree for its main root"
                ))
            })?;
            (main.id.clone(), project.root.clone(), main.root.clone())
        };

        let previous_active = self.active.clone();
        let was_active = self.active.as_ref().is_some_and(|active| {
            &active.project_id == project_id && &active.worktree_id == worktree_id
        });

        let removed = {
            let project = self.projects.get_mut(project_id).ok_or_else(|| {
                invalid_context(format!("project `{project_id}` is not registered"))
            })?;
            project.unregister_worktree(worktree_id)?
        };

        if was_active {
            self.active = Some(ActiveWorkspaceContext {
                project_id: project_id.clone(),
                worktree_id: main_id,
                project_root,
                worktree_root: main_root,
            });
        }

        if let Err(err) = self.validate(paths) {
            if let Some(project) = self.projects.get_mut(project_id) {
                project.worktrees.insert(removed.id.clone(), removed);
            }
            self.active = previous_active;
            return Err(err);
        }

        Ok(removed)
    }

    /// Atomically selects a registered project/worktree pair.
    ///
    /// The complete next identity is built and validated before replacing [`Self::active`]. Any
    /// error leaves the previous active context unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::InvalidWorkspaceContext`] for malformed registry data or when the
    /// project/worktree pair is not registered. An error leaves the active context untouched.
    pub fn activate(
        &mut self,
        paths: &KovaPaths,
        project_id: &ProjectId,
        worktree_id: &WorktreeId,
    ) -> Result<&ActiveWorkspaceContext, ProjectError> {
        self.validate(paths)?;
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
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::InvalidWorkspaceContext`] when stored context is inconsistent.
    pub fn active_session(
        &self,
        paths: &KovaPaths,
    ) -> Result<Option<&WorkspaceSession>, ProjectError> {
        self.validate(paths)?;
        let Some(active) = self.active.as_ref() else {
            return Ok(None);
        };
        let project = self.projects.get(&active.project_id);
        let session = project
            .and_then(|project| project.worktrees.get(&active.worktree_id))
            .map(|worktree| &worktree.session);
        Ok(session)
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
        paths: &KovaPaths,
    ) -> Result<Option<(&ProjectWorkspace, &WorktreeWorkspace)>, ProjectError> {
        self.validate(paths)?;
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

    /// Validates stable IDs, map ownership, canonical roots, sessions and the active context.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::InvalidWorkspaceContext`] when stored fields disagree, or a path
    /// error when one of the registered physical roots cannot be resolved.
    pub fn validate(&self, paths: &KovaPaths) -> Result<(), ProjectError> {
        if self.schema_version != WORKSPACE_CONTEXTS_SCHEMA_VERSION {
            return Err(invalid_context(format!(
                "unsupported workspace context schema version {}",
                self.schema_version
            )));
        }

        let mut roots = BTreeSet::new();
        for (project_key, project) in &self.projects {
            validate_project(project, project_key, paths, &mut roots)?;
        }

        if let Some(active) = &self.active {
            let project = self.projects.get(&active.project_id).ok_or_else(|| {
                invalid_context(format!(
                    "active project `{}` is not registered",
                    active.project_id
                ))
            })?;
            let worktree = project.worktrees.get(&active.worktree_id).ok_or_else(|| {
                invalid_context(format!(
                    "active worktree `{}` is not registered in project `{}`",
                    active.worktree_id, active.project_id
                ))
            })?;
            if active.project_id != project.id
                || active.worktree_id != worktree.id
                || active.project_root != project.root
                || active.worktree_root != worktree.root
            {
                return Err(invalid_context(
                    "active context IDs or roots do not match their registered owners".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Loads the persisted project/worktree context registry, if it exists.
///
/// # Errors
///
/// Returns [`ProjectError::Io`], [`ProjectError::CorruptedSession`],
/// [`ProjectError::UnsupportedSessionVersion`] or [`ProjectError::InvalidWorkspaceContext`] for
/// invalid persisted data.
pub fn load_workspace_contexts(
    paths: &KovaPaths,
) -> Result<Option<WorkspaceContexts>, ProjectError> {
    let path = paths.cache_dir().join(WORKSPACE_CONTEXTS_FILE);
    let Some(mut contexts) = super::session::read_json_optional::<WorkspaceContexts>(&path)? else {
        return Ok(None);
    };
    if contexts.schema_version != WORKSPACE_CONTEXTS_SCHEMA_VERSION {
        return Err(ProjectError::UnsupportedSessionVersion {
            path,
            version: contexts.schema_version,
        });
    }
    for project in contexts.projects.values_mut() {
        for worktree in project.worktrees.values_mut() {
            worktree.session.sanitize_against_project(&worktree.root);
        }
    }
    contexts.validate(paths)?;
    Ok(Some(contexts))
}

/// Atomically saves the project/worktree context registry under Kova's cache directory.
///
/// # Errors
///
/// Returns an I/O or serialization error, or [`ProjectError::InvalidWorkspaceContext`] when the
/// model contains inconsistent identities or roots.
pub fn save_workspace_contexts(
    paths: &KovaPaths,
    contexts: &WorkspaceContexts,
) -> Result<PathBuf, ProjectError> {
    contexts.validate(paths)?;
    let dir = paths.cache_dir();
    std::fs::create_dir_all(dir).map_err(|error| ProjectError::Io {
        path: dir.to_path_buf(),
        message: error.to_string(),
    })?;
    super::session::write_json_atomic(dir, WORKSPACE_CONTEXTS_FILE, "workspace-contexts", contexts)
}

fn validate_project(
    project: &ProjectWorkspace,
    map_key: &ProjectId,
    paths: &KovaPaths,
    registered_roots: &mut BTreeSet<PathBuf>,
) -> Result<(), ProjectError> {
    if &project.id != map_key {
        return Err(invalid_context(format!(
            "project map key `{map_key}` does not match object ID `{}`",
            project.id
        )));
    }

    let canonical_project_root = ensure_canonical_dir(&project.root)?;
    if canonical_project_root != project.root {
        return Err(invalid_context(format!(
            "project root `{}` is not canonical (expected `{}`)",
            project.root.display(),
            canonical_project_root.display()
        )));
    }
    let expected_project_id = ProjectId::from_root(&project.root, paths)?;
    if project.id != expected_project_id {
        return Err(invalid_context(format!(
            "project ID `{}` does not match root `{}`",
            project.id,
            project.root.display()
        )));
    }
    if !project
        .worktrees
        .values()
        .any(|worktree| worktree.root == project.root)
    {
        return Err(invalid_context(format!(
            "project `{}` has no worktree for its main root",
            project.id
        )));
    }

    for (worktree_key, worktree) in &project.worktrees {
        if worktree_key != &worktree.id {
            return Err(invalid_context(format!(
                "worktree map key `{worktree_key}` does not match object ID `{}`",
                worktree.id
            )));
        }
        let canonical_worktree_root = ensure_canonical_dir(&worktree.root)?;
        if canonical_worktree_root != worktree.root {
            return Err(invalid_context(format!(
                "worktree root `{}` is not canonical (expected `{}`)",
                worktree.root.display(),
                canonical_worktree_root.display()
            )));
        }
        let expected_worktree_id = WorktreeId::from_root(&worktree.root, paths)?;
        if worktree.id != expected_worktree_id {
            return Err(invalid_context(format!(
                "worktree ID `{}` does not match root `{}`",
                worktree.id,
                worktree.root.display()
            )));
        }
        if !registered_roots.insert(worktree.root.clone()) {
            return Err(invalid_context(format!(
                "physical worktree root `{}` is registered more than once",
                worktree.root.display()
            )));
        }

        let session_root = ensure_canonical_dir(&worktree.session.project_root)?;
        if session_root != worktree.root
            || worktree.session.schema_version != super::session::SESSION_SCHEMA_VERSION
            || worktree.session.workspace_hash != paths.workspace_hash(&worktree.root)?
        {
            return Err(invalid_context(format!(
                "session metadata does not match worktree `{}`",
                worktree.id
            )));
        }
        let mut sanitized_session = worktree.session.clone();
        sanitized_session.sanitize_against_project(&worktree.root);
        if sanitized_session != worktree.session {
            return Err(invalid_context(format!(
                "session for worktree `{}` contains invalid or out-of-root paths",
                worktree.id
            )));
        }
    }
    Ok(())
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
            .activate(&paths, &a_id, &a_main)
            .expect("activate project a main")
            .clone();
        assert_eq!(
            initial.worktree_root,
            project_a.canonicalize().expect("canonical a")
        );
        contexts
            .activate(&paths, &a_id, &a_feature)
            .expect("activate project a feature");
        assert_eq!(
            contexts.active.as_ref().expect("active").worktree_id,
            a_feature
        );
        contexts
            .activate(&paths, &b_id, &b_main)
            .expect("activate project b");

        let before_failure = contexts.active.clone();
        assert!(matches!(
            contexts.activate(&paths, &a_id, &b_main),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));
        assert_eq!(contexts.active, before_failure);
    }

    #[test]
    fn registration_rejects_mismatched_project_worktree_ids_and_map_keys() {
        let temp = TempDir::new().expect("temporary directory");
        let paths = paths(&temp);
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).expect("project root");
        let valid = ProjectWorkspace::open(&root, &paths).expect("valid project");
        let mut contexts = WorkspaceContexts::default();

        let mut bad_project_id = valid.clone();
        bad_project_id.id = ProjectId("forged-project-id".to_owned());
        assert!(matches!(
            contexts.register_project(bad_project_id, &paths),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));

        let mut bad_worktree_id = valid.clone();
        let (key, mut worktree) = bad_worktree_id
            .worktrees
            .iter()
            .next()
            .map(|(key, value)| (key.clone(), value.clone()))
            .expect("main worktree");
        worktree.id = WorktreeId("forged-worktree-id".to_owned());
        bad_worktree_id.worktrees.insert(key, worktree);
        assert!(matches!(
            contexts.register_project(bad_worktree_id, &paths),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));

        let mut bad_worktree_key = valid.clone();
        let (_, worktree) = bad_worktree_key
            .worktrees
            .pop_first()
            .expect("main worktree");
        bad_worktree_key
            .worktrees
            .insert(WorktreeId("forged-map-key".to_owned()), worktree);
        assert!(matches!(
            contexts.register_project(bad_worktree_key, &paths),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));
        assert!(contexts.projects.is_empty());
    }

    #[test]
    fn malformed_active_context_is_rejected_by_activation_load_and_save() {
        let temp = TempDir::new().expect("temporary directory");
        let paths = paths(&temp);
        let root = temp.path().join("project");
        let other_root = temp.path().join("other");
        std::fs::create_dir_all(&root).expect("project root");
        std::fs::create_dir_all(&other_root).expect("other root");
        let mut contexts = WorkspaceContexts::default();
        let project_id = contexts.open_project(&root, &paths).expect("open project");
        let worktree_id = contexts.projects[&project_id]
            .worktrees
            .keys()
            .next()
            .expect("main worktree")
            .clone();
        contexts
            .activate(&paths, &project_id, &worktree_id)
            .expect("activate project");
        let valid_active = contexts.active.clone();
        contexts
            .active
            .as_mut()
            .expect("active context")
            .worktree_root = other_root.canonicalize().expect("canonical other root");
        let malformed_active = contexts.active.clone();

        assert!(matches!(
            contexts.active_session(&paths),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));
        assert!(matches!(
            contexts.activate(&paths, &project_id, &worktree_id),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));
        assert_eq!(contexts.active, malformed_active);
        assert!(matches!(
            contexts.save(&paths),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));

        let cache_dir = paths.cache_dir();
        std::fs::create_dir_all(cache_dir).expect("cache directory");
        let serialized = serde_json::to_vec(&contexts).expect("serialize malformed context");
        std::fs::write(cache_dir.join("workspace_contexts.json"), serialized)
            .expect("write malformed context fixture");
        assert!(matches!(
            load_workspace_contexts(&paths),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));

        contexts.active = valid_active;
        contexts.validate(&paths).expect("restored valid context");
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
            .worktree_for_path(&source, &paths)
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
        let mut noncanonical = contexts.projects[&project_id].clone();
        noncanonical.root = alias.clone();
        let mut another_context = WorkspaceContexts::default();
        assert!(matches!(
            another_context.register_project(noncanonical, &paths),
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));

        let (_, worktree) = contexts
            .worktree_for_path(&alias.join("src/main.rs"), &paths)
            .expect("canonicalize alias path")
            .expect("path maps to a worktree");
        assert_eq!(worktree.id, worktree_id);
        assert_eq!(worktree.root, root.canonicalize().expect("canonical root"));
    }

    #[cfg(unix)]
    #[test]
    fn loading_registry_sanitizes_tabs_retargeted_to_symlinks_outside_worktree() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("temporary directory");
        let paths = paths(&temp);
        let project_root = temp.path().join("project");
        let source = project_root.join("src/Keep.rs");
        let secret = temp.path().join("secret.txt");
        std::fs::create_dir_all(source.parent().expect("source parent")).expect("source directory");
        std::fs::write(&source, "fn keep() {}").expect("source file");
        std::fs::write(&secret, "secret").expect("outside secret");

        let mut contexts = WorkspaceContexts::default();
        let project_id = contexts
            .open_project(&project_root, &paths)
            .expect("open project");
        let worktree_id = contexts.projects[&project_id]
            .worktrees
            .keys()
            .next()
            .expect("main worktree")
            .clone();
        contexts
            .projects
            .get_mut(&project_id)
            .expect("project")
            .worktrees
            .get_mut(&worktree_id)
            .expect("worktree")
            .session
            .open_or_focus_tab(OpenTabState::new(PathBuf::from("src/Keep.rs")));
        contexts
            .activate(&paths, &project_id, &worktree_id)
            .expect("activate project");
        contexts.save(&paths).expect("save safe session");

        std::fs::remove_file(&source).expect("remove source before symlink replacement");
        symlink(&secret, &source).expect("replace source with external symlink");

        let loaded = load_workspace_contexts(&paths)
            .expect("load and sanitize persisted contexts")
            .expect("context registry exists");
        let active_session = loaded
            .active_session(&paths)
            .expect("validated active session")
            .expect("active context exists");
        assert_eq!(active_session.open_tabs.len(), 0);
    }

    #[test]
    fn worktree_workspace_exposes_canonical_boundary_and_deterministic_port() {
        let temp = TempDir::new().expect("temporary directory");
        let paths = paths(&temp);
        let wt_a = temp.path().join("wt-a");
        let wt_b = temp.path().join("wt-b");
        std::fs::create_dir_all(wt_a.join("src")).expect("wt-a");
        std::fs::create_dir_all(&wt_b).expect("wt-b");
        std::fs::write(wt_a.join("src/lib.rs"), "pub fn ok() {}\n").expect("lib.rs");

        let project = ProjectWorkspace::open(&wt_a, &paths).expect("open wt-a");
        let worktree = project.worktrees.values().next().expect("main worktree");
        let boundary = worktree.path_boundary(&[]).expect("worktree boundary");
        assert_eq!(boundary.root(), worktree.root.as_path());
        assert!(boundary.resolve_existing(Path::new("src/lib.rs")).is_ok());
        assert!(boundary.resolve_existing(Path::new("../wt-b")).is_err());

        let offset = worktree.port_offset();
        assert!((1..=999).contains(&offset));
        assert_eq!(worktree.port(8080), Some(8080 + offset));
    }

    #[test]
    fn main_base_cannot_be_unregistered_and_linked_fallback_switches_active_to_main() {
        let temp = TempDir::new().expect("temporary directory");
        let paths = paths(&temp);
        let main_root = temp.path().join("main-repo");
        let linked_root = temp.path().join("linked-task");
        std::fs::create_dir_all(&main_root).expect("main dir");
        std::fs::create_dir_all(&linked_root).expect("linked dir");

        let mut contexts = WorkspaceContexts::default();
        let project_id = add_project(&mut contexts, &main_root, &paths);
        let main_id = contexts.projects[&project_id]
            .main_worktree_id()
            .expect("main BASE worktree id");
        assert!(contexts.projects[&project_id].is_main_worktree(&main_id));

        let linked_id = contexts
            .register_worktree(&project_id, &linked_root, &paths)
            .expect("register linked worktree");
        assert!(!contexts.projects[&project_id].is_main_worktree(&linked_id));

        contexts
            .activate(&paths, &project_id, &linked_id)
            .expect("activate linked worktree");

        // Attempting to unregister main BASE must fail and keep active context intact.
        let main_err = contexts.unregister_worktree(&project_id, &main_id, &paths);
        assert!(matches!(
            main_err,
            Err(ProjectError::InvalidWorkspaceContext { .. })
        ));
        assert_eq!(
            contexts.active.as_ref().map(|active| &active.worktree_id),
            Some(&linked_id)
        );

        // Simulate git worktree remove deleting the linked directory before unregistering.
        std::fs::remove_dir_all(&linked_root).expect("remove linked dir");

        let removed = contexts
            .unregister_worktree(&project_id, &linked_id, &paths)
            .expect("unregister linked worktree");
        assert_eq!(removed.id, linked_id);
        assert!(
            !contexts.projects[&project_id]
                .worktrees
                .contains_key(&linked_id)
        );

        let active = contexts.active.as_ref().expect("fallback active context");
        assert_eq!(active.project_id, project_id);
        assert_eq!(active.worktree_id, main_id);
        assert_eq!(active.worktree_root, contexts.projects[&project_id].root);

        contexts.validate(&paths).expect("valid after fallback");
        contexts.save(&paths).expect("save after unregister");
        let restored = load_workspace_contexts(&paths)
            .expect("load contexts")
            .expect("registry present");
        assert_eq!(restored, contexts);
    }
}
