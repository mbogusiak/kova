//! Headless project workspace model, `.gitignore`-aware scanner, and Omarchy session storage.
//!
//! In accordance with Kova's Omarchy architecture, inspecting and scanning a user project
//! repository never creates hidden directories (such as `.idea/` or `.kova/`) inside the
//! project root. Ephemeral workspace state is persisted exclusively under
//! `~/.cache/kova/workspaces/<hash>/`.

pub mod active;
pub mod build_tool;
pub mod editor_context;
pub mod modules;
pub mod recent;
pub mod scanner;
pub mod session;
pub mod workspace;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use kova_config::{KovaPaths, PathsError};
use serde::{Deserialize, Serialize};

pub use active::{ActiveProject, ProjectGeneration, ProjectPhase};
pub use build_tool::{
    BuildCommandOptions, BuildToolCommand, BuildToolKind, BuildToolProject, BuildTreeNode,
    NodeScriptLaunchSpec, PackageJsonScript, build_node_script_launch, build_tool_command,
    detect_build_tool, detect_node_dev_base_port, gradle_debug_command, gradle_test_command,
    is_dev_server_script, merge_gradle_live_tasks, parse_build_tool_project,
    parse_gradle_tasks_output, parse_package_json_scripts, parse_package_json_scripts_from_str,
    resolve_build_tool_root,
};
pub use editor_context::{
    CursorScrollState, EditorDocumentKey, EditorDocumentMode, EditorTabKind, WorktreeContextKey,
};
pub use modules::{
    ModuleRole, WorkspaceModule, discover_workspace_modules, distinct_module_stacks,
    module_for_path, resolve_jvm_module_root, resolve_module_root_for_markers,
    stack_label_for_build_system,
};
pub use recent::{MAX_RECENT_PROJECTS_IN_MENU, RecentProject, RecentProjectsStore};
pub use scanner::{
    DEFAULT_IGNORED_MAX_DEPTH, DEFAULT_MAX_ENTRIES, ProjectFileEntry, ProjectNode, ProjectNodeId,
    ProjectNodeKind, ProjectScanOptions, ProjectTree, scan_project,
};
pub use session::{
    MAX_RECENT_FILES, MAX_RECENT_WORKSPACES, OpenTabState, RecentWorkspaceEntry, RecentWorkspaces,
    SESSION_SCHEMA_VERSION, SessionLayoutState, WorkspaceSession, is_safe_relative_path,
    load_recent_workspaces, load_workspace_session, load_workspace_session_or_default,
    record_recent_workspace, save_recent_workspaces, save_workspace_session,
};
pub use workspace::{
    ActiveWorkspaceContext, ProjectId, ProjectWorkspace, WORKSPACE_CONTEXTS_SCHEMA_VERSION,
    WorkspaceContexts, WorktreeId, WorktreeWorkspace, load_workspace_contexts,
    save_workspace_contexts,
};

const GRADLE_MARKERS: [&str; 5] = [
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "gradlew",
];

const MAVEN_MARKER: &str = "pom.xml";
const CARGO_MARKER: &str = "Cargo.toml";
const PUBSPEC_MARKER: &str = "pubspec.yaml";
const PACKAGE_JSON_MARKER: &str = "package.json";
const TSCONFIG_MARKER: &str = "tsconfig.json";
const PNPM_WORKSPACE_MARKER: &str = "pnpm-workspace.yaml";
const MAX_PACKAGE_JSON_BYTES: u64 = 1024 * 1024;
const MAX_MONOREPO_WORKSPACE_MANIFESTS: usize = 32;

const NODE_CONFIG_MARKERS: [&str; 12] = [
    "vite.config.ts",
    "vite.config.js",
    "vite.config.mts",
    "vite.config.mjs",
    "vite.config.cts",
    "vite.config.cjs",
    "next.config.ts",
    "next.config.js",
    "next.config.mts",
    "next.config.mjs",
    "next.config.cts",
    "next.config.cjs",
];

const REACT_DEPENDENCY_MARKERS: [&str; 5] =
    ["react", "react-dom", "next", "gatsby", "@remix-run/react"];

const MONOREPO_ROOT_MARKERS: [&str; 3] = [PNPM_WORKSPACE_MARKER, "turbo.json", "nx.json"];

/// Errors returned while inspecting a project, scanning its tree, or persisting session state.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectError {
    /// Target project directory does not exist.
    #[error("project directory does not exist: `{path}`")]
    NotFound {
        /// Path that was not found.
        path: PathBuf,
    },
    /// Target path exists on disk, but is not a directory.
    #[error("project path is not a directory: `{path}`")]
    NotADirectory {
        /// Path that is not a directory.
        path: PathBuf,
    },
    /// Filesystem I/O failure during project inspection or session persistence.
    #[error("I/O error at `{path}`: {message}")]
    Io {
        /// Filesystem path associated with the failure.
        path: PathBuf,
        /// Underlying OS error description.
        message: String,
    },
    /// Failure resolving Omarchy paths or workspace hashes via [`KovaPaths`].
    #[error(transparent)]
    Paths(#[from] PathsError),
    /// Non-recoverable failure while walking the project directory tree.
    #[error("failed to walk project tree{}: {message}", path.as_ref().map_or_else(String::new, |p| format!(" at `{}`", p.display())))]
    Walk {
        /// Optional path where traversal failed.
        path: Option<PathBuf>,
        /// Underlying walker error message.
        message: String,
    },
    /// `session.json` or `recent_workspaces.json` contains malformed JSON.
    #[error("corrupted session file `{path}`: {message}")]
    CorruptedSession {
        /// Path to the corrupted JSON file.
        path: PathBuf,
        /// Deserialization error message.
        message: String,
    },
    /// Session file declares a `schema_version` unsupported by this version of Kova.
    #[error("unsupported session schema version {version} in `{path}`")]
    UnsupportedSessionVersion {
        /// Path to the session file.
        path: PathBuf,
        /// Unsupported schema version found in the file.
        version: u32,
    },
    /// Relative path violates project containment rules (absolute, `..`, `.`, empty, or NUL).
    #[error("invalid project-relative path `{path}`: {reason}")]
    InvalidProjectPath {
        /// Rejected path value.
        path: PathBuf,
        /// Explanation of why the path was rejected.
        reason: String,
    },
    /// Project/worktree identities or their ownership relationship are inconsistent.
    #[error("invalid workspace context: {message}")]
    InvalidWorkspaceContext {
        /// Explanation of the invalid project/worktree context.
        message: String,
    },
}

/// Detected build system at the root of a project workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildSystemKind {
    /// Gradle build detected (`build.gradle`, `build.gradle.kts`, `settings.gradle*`, or `gradlew`).
    Gradle,
    /// Maven build detected (`pom.xml`).
    Maven,
    /// Cargo build detected (`Cargo.toml`).
    Cargo,
    /// Flutter project detected (`pubspec.yaml` declares `flutter`).
    Flutter,
    /// Dart package detected (`pubspec.yaml` without Flutter dependency).
    Dart,
    /// React ecosystem project detected (`package.json` or monorepo workspace depends on React/Next/Gatsby/Remix).
    React,
    /// Node.js / TypeScript / JavaScript project detected without a React dependency.
    Node,
    /// Both Gradle and Maven build markers exist at the project root.
    Mixed,
    /// No supported build marker was detected at the project root.
    Unknown,
}

/// Detected JavaScript/TypeScript package manager for a Node.js or React workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodePackageManager {
    /// pnpm (`pnpm-lock.yaml` or `"packageManager": "pnpm@..."`).
    Pnpm,
    /// Yarn (`yarn.lock` or `"packageManager": "yarn@..."`).
    Yarn,
    /// Bun (`bun.lock`, `bun.lockb`, or `"packageManager": "bun@..."`).
    Bun,
    /// npm (`package-lock.json`, `"packageManager": "npm@..."`, or default when `package.json` exists).
    Npm,
}

impl NodePackageManager {
    /// Detects the Node package manager at `root` via $O(1)$ lockfile and root `package.json` checks.
    ///
    /// Returns `None` when neither a JS/TS lockfile nor a root `package.json` is present.
    #[must_use]
    pub fn detect(root: &Path) -> Option<Self> {
        if root.join("pnpm-lock.yaml").is_file() {
            return Some(Self::Pnpm);
        }
        if root.join("yarn.lock").is_file() {
            return Some(Self::Yarn);
        }
        if root.join("bun.lock").is_file() || root.join("bun.lockb").is_file() {
            return Some(Self::Bun);
        }
        if root.join("package-lock.json").is_file() || root.join("npm-shrinkwrap.json").is_file() {
            return Some(Self::Npm);
        }

        let pkg_path = root.join(PACKAGE_JSON_MARKER);
        if !pkg_path.is_file() {
            return None;
        }

        if let Some(pkg) = read_package_json(&pkg_path)
            && let Some(declared) = pkg
                .get("packageManager")
                .and_then(serde_json::Value::as_str)
            && let Some(parsed) = parse_package_manager_field(declared)
        {
            return Some(parsed);
        }

        Some(Self::Npm)
    }

    /// CLI binary name for this package manager (`"pnpm"`, `"yarn"`, `"bun"`, or `"npm"`).
    #[must_use]
    pub const fn command_name(self) -> &'static str {
        match self {
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Bun => "bun",
            Self::Npm => "npm",
        }
    }
}

/// Returns `true` when `root` is a JavaScript/TypeScript monorepo (`pnpm-workspace.yaml`,
/// `turbo.json`, `nx.json`, or a `workspaces` field in root `package.json`).
#[must_use]
pub fn is_monorepo(root: &Path) -> bool {
    if MONOREPO_ROOT_MARKERS
        .iter()
        .any(|marker| root.join(marker).is_file())
    {
        return true;
    }

    let pkg_path = root.join(PACKAGE_JSON_MARKER);
    if !pkg_path.is_file() {
        return false;
    }

    read_package_json(&pkg_path).is_some_and(|pkg| package_json_has_workspaces(&pkg))
}

impl BuildSystemKind {
    /// Detects the build system at `root` using fast root-level marker checks without scanning `node_modules`.
    #[must_use]
    pub fn detect(root: &Path) -> Self {
        if root.join(PUBSPEC_MARKER).is_file() {
            let pubspec = std::fs::read_to_string(root.join(PUBSPEC_MARKER)).unwrap_or_default();
            return if pubspec_uses_flutter(&pubspec) {
                Self::Flutter
            } else {
                Self::Dart
            };
        }
        let has_gradle = GRADLE_MARKERS
            .iter()
            .any(|marker| root.join(marker).is_file());
        let has_maven = root.join(MAVEN_MARKER).is_file();
        let has_cargo = root.join(CARGO_MARKER).is_file();

        match (has_gradle, has_maven, has_cargo) {
            (true, true, _) => Self::Mixed,
            (true, false, _) => Self::Gradle,
            (false, true, _) => Self::Maven,
            (false, false, true) => Self::Cargo,
            (false, false, false) => detect_node_or_react(root),
        }
    }
}

fn detect_node_or_react(root: &Path) -> BuildSystemKind {
    let pkg_path = root.join(PACKAGE_JSON_MARKER);
    let has_package_json = pkg_path.is_file();
    let root_pkg = if has_package_json {
        read_package_json(&pkg_path)
    } else {
        None
    };

    if root_pkg.as_ref().is_some_and(package_json_has_react) {
        return BuildSystemKind::React;
    }

    let has_pnpm_workspace = root.join(PNPM_WORKSPACE_MARKER).is_file();
    let has_pkg_workspaces = root_pkg.as_ref().is_some_and(package_json_has_workspaces);
    if (has_pnpm_workspace || has_pkg_workspaces)
        && monorepo_workspace_has_react(root, root_pkg.as_ref(), has_pnpm_workspace)
    {
        return BuildSystemKind::React;
    }

    if has_package_json
        || has_pnpm_workspace
        || root.join(TSCONFIG_MARKER).is_file()
        || NODE_CONFIG_MARKERS
            .iter()
            .any(|marker| root.join(marker).is_file())
    {
        return BuildSystemKind::Node;
    }

    BuildSystemKind::Unknown
}

fn read_package_json(path: &Path) -> Option<serde_json::Value> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_PACKAGE_JSON_BYTES {
        return None;
    }
    let contents = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&contents).ok()
}

fn parse_package_manager_field(raw: &str) -> Option<NodePackageManager> {
    let trimmed = raw.trim();
    let name = trimmed.split('@').next().unwrap_or(trimmed).trim();
    match name {
        "pnpm" => Some(NodePackageManager::Pnpm),
        "yarn" => Some(NodePackageManager::Yarn),
        "bun" => Some(NodePackageManager::Bun),
        "npm" => Some(NodePackageManager::Npm),
        _ => None,
    }
}

fn package_json_has_react(pkg: &serde_json::Value) -> bool {
    const DEP_SECTIONS: [&str; 3] = ["dependencies", "devDependencies", "peerDependencies"];
    DEP_SECTIONS.iter().any(|section| {
        pkg.get(*section)
            .and_then(serde_json::Value::as_object)
            .is_some_and(|deps| {
                REACT_DEPENDENCY_MARKERS
                    .iter()
                    .any(|marker| deps.contains_key(*marker))
            })
    })
}

fn package_json_workspaces(pkg: &serde_json::Value) -> Vec<&str> {
    let Some(workspaces) = pkg.get("workspaces") else {
        return Vec::new();
    };
    let array = workspaces.as_array().or_else(|| {
        workspaces
            .as_object()
            .and_then(|obj| obj.get("packages"))
            .and_then(serde_json::Value::as_array)
    });
    array.map_or_else(Vec::new, |items| {
        items.iter().filter_map(serde_json::Value::as_str).collect()
    })
}

fn package_json_has_workspaces(pkg: &serde_json::Value) -> bool {
    !package_json_workspaces(pkg).is_empty()
}

fn pnpm_workspace_patterns(root: &Path) -> Vec<String> {
    let Ok(contents) = std::fs::read_to_string(root.join(PNPM_WORKSPACE_MARKER)) else {
        return Vec::new();
    };
    let mut in_packages = false;
    let mut patterns = Vec::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.chars().next().is_some_and(char::is_whitespace) {
            in_packages = trimmed == "packages:";
            continue;
        }
        if !in_packages {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('-') {
            let entry = rest
                .trim()
                .trim_matches(|ch| ch == '\'' || ch == '"')
                .trim();
            if !entry.is_empty() {
                patterns.push(entry.to_owned());
            }
        }
    }
    patterns
}

fn monorepo_workspace_has_react(
    root: &Path,
    root_pkg: Option<&serde_json::Value>,
    has_pnpm_workspace: bool,
) -> bool {
    let mut patterns: Vec<String> = root_pkg.map_or_else(Vec::new, |pkg| {
        package_json_workspaces(pkg)
            .into_iter()
            .map(str::to_owned)
            .collect()
    });
    if has_pnpm_workspace {
        patterns.extend(pnpm_workspace_patterns(root));
    }

    let mut checked = 0usize;
    for pattern in patterns {
        if checked >= MAX_MONOREPO_WORKSPACE_MANIFESTS {
            break;
        }
        let clean = pattern.trim().trim_start_matches("./");
        if clean.is_empty()
            || clean.starts_with('!')
            || clean.contains("..")
            || clean.contains("node_modules")
        {
            continue;
        }

        if let Some(prefix) = clean
            .strip_suffix("/**")
            .or_else(|| clean.strip_suffix("/*"))
            .or_else(|| (clean == "*").then_some(""))
        {
            let search_dir = if prefix.is_empty() {
                root.to_path_buf()
            } else {
                root.join(prefix)
            };
            let Ok(entries) = std::fs::read_dir(search_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if checked >= MAX_MONOREPO_WORKSPACE_MANIFESTS {
                    break;
                }
                let file_name = entry.file_name();
                let name = file_name.to_string_lossy();
                if name == "node_modules" || name.starts_with('.') {
                    continue;
                }
                let pkg_path = entry.path().join(PACKAGE_JSON_MARKER);
                if !pkg_path.is_file() {
                    continue;
                }
                checked += 1;
                if read_package_json(&pkg_path).is_some_and(|pkg| package_json_has_react(&pkg)) {
                    return true;
                }
            }
        } else {
            let pkg_path = root.join(clean).join(PACKAGE_JSON_MARKER);
            if !pkg_path.is_file() {
                continue;
            }
            checked += 1;
            if read_package_json(&pkg_path).is_some_and(|pkg| package_json_has_react(&pkg)) {
                return true;
            }
        }
    }

    false
}

fn pubspec_uses_flutter(contents: &str) -> bool {
    let mut in_dependencies = false;
    for line in contents.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.chars().next().is_some_and(char::is_whitespace) {
            if in_dependencies && line.trim_start().starts_with("flutter:") {
                return true;
            }
        } else {
            in_dependencies = matches!(line.trim_end(), "dependencies:" | "dev_dependencies:");
        }
    }
    false
}

/// Read-only descriptor for a Kova project workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMetadata {
    /// Canonicalized filesystem root of the project.
    pub root: PathBuf,
    /// Display name derived from the final path component of `root`.
    pub name: String,
    /// Deterministic 32-character hex `SHA-256` hash of `root`.
    pub workspace_hash: String,
    /// Ephemeral Omarchy cache directory (`~/.cache/kova/workspaces/<hash>`).
    pub cache_dir: PathBuf,
    /// Path to the optional explicit `<project_root>/kova.toml` file.
    pub kova_toml_path: PathBuf,
    /// Whether `<project_root>/kova.toml` currently exists as a regular file.
    pub has_kova_toml: bool,
    /// Build system detected at the project root.
    pub build_system: BuildSystemKind,
    /// Detected Node.js package manager, when JS/TS manifests or lockfiles exist.
    pub node_package_manager: Option<NodePackageManager>,
    /// Whether the project root is a JS/TS monorepo (`pnpm-workspace.yaml`, `turbo.json`, `nx.json`, or `workspaces`).
    pub is_monorepo: bool,
}

impl ProjectMetadata {
    /// Inspects `root` and computes Omarchy metadata without creating any files or directories.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError::NotFound`] if `root` does not exist,
    /// [`ProjectError::NotADirectory`] if `root` is not a directory,
    /// [`ProjectError::Io`] if canonicalization or metadata lookup fails, or
    /// [`ProjectError::Paths`] if workspace hash resolution fails.
    pub fn inspect(root: &Path, paths: &KovaPaths) -> Result<Self, ProjectError> {
        let canonical_root = ensure_canonical_dir(root)?;
        let name = project_display_name(&canonical_root);
        let workspace_hash = paths.workspace_hash(&canonical_root)?;
        let cache_dir = paths.workspace_cache_dir(&canonical_root)?;
        let kova_toml_path = KovaPaths::project_config_file(&canonical_root);
        let has_kova_toml = kova_toml_path.is_file();
        let build_system = BuildSystemKind::detect(&canonical_root);
        let node_package_manager = NodePackageManager::detect(&canonical_root);
        let is_monorepo = is_monorepo(&canonical_root);

        Ok(Self {
            root: canonical_root,
            name,
            workspace_hash,
            cache_dir,
            kova_toml_path,
            has_kova_toml,
            build_system,
            node_package_manager,
            is_monorepo,
        })
    }
}

/// High-level opened workspace combining metadata, scanned file tree, and session state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// Project metadata and Omarchy cache locations.
    pub metadata: ProjectMetadata,
    /// Scanned project file tree respecting `.gitignore`.
    pub tree: ProjectTree,
    /// Sanitized workspace session restored from cache (or initialized empty).
    pub session: WorkspaceSession,
    /// Optional diagnostic warning produced if a corrupted session file fell back to defaults.
    pub session_warning: Option<String>,
}

impl Project {
    /// Opens a project using default [`ProjectScanOptions`], restoring its sanitized session.
    ///
    /// Never creates files or directories inside `root`.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`ProjectMetadata::inspect`] or [`scan_project`].
    pub fn open(root: &Path, paths: &KovaPaths) -> Result<Self, ProjectError> {
        Self::open_with_options(root, paths, &ProjectScanOptions::default())
    }

    /// Opens a project with explicit [`ProjectScanOptions`], restoring its sanitized session.
    ///
    /// Never creates files or directories inside `root`.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`ProjectMetadata::inspect`] or [`scan_project`].
    pub fn open_with_options(
        root: &Path,
        paths: &KovaPaths,
        options: &ProjectScanOptions,
    ) -> Result<Self, ProjectError> {
        let metadata = ProjectMetadata::inspect(root, paths)?;
        let tree = scan_project(&metadata.root, options)?;
        let (session, session_warning) = load_workspace_session_or_default(paths, &metadata);

        Ok(Self {
            metadata,
            tree,
            session,
            session_warning,
        })
    }

    /// Re-scans the entire project tree with `options`.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`scan_project`].
    pub fn rescan(&mut self, options: &ProjectScanOptions) -> Result<(), ProjectError> {
        self.tree = scan_project(&self.metadata.root, options)?;
        Ok(())
    }

    /// Re-scans a single subtree `dir_rel_path` relative to the project root.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`ProjectTree::rescan_subtree`].
    pub fn rescan_subtree(
        &mut self,
        dir_rel_path: &Path,
        options: &ProjectScanOptions,
    ) -> Result<(), ProjectError> {
        self.tree
            .rescan_subtree(&self.metadata.root, dir_rel_path, options)
    }

    /// Persists the current [`WorkspaceSession`] atomically into Omarchy cache storage.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`save_workspace_session`].
    pub fn save_session(&self, paths: &KovaPaths) -> Result<PathBuf, ProjectError> {
        save_workspace_session(paths, &self.session)
    }
}

pub(crate) fn ensure_canonical_dir(root: &Path) -> Result<PathBuf, ProjectError> {
    match std::fs::metadata(root) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(ProjectError::NotADirectory {
                    path: root.to_path_buf(),
                });
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(ProjectError::NotFound {
                path: root.to_path_buf(),
            });
        }
        Err(err) => {
            return Err(ProjectError::Io {
                path: root.to_path_buf(),
                message: err.to_string(),
            });
        }
    }

    let canonical = std::fs::canonicalize(root).map_err(|err| ProjectError::Io {
        path: root.to_path_buf(),
        message: err.to_string(),
    })?;

    if !canonical.is_dir() {
        return Err(ProjectError::NotADirectory { path: canonical });
    }

    Ok(canonical)
}

/// Display name of a project root: its final path component (`kova-project` for `/`).
#[must_use]
pub fn project_display_name(root: &Path) -> String {
    root.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "kova-project".to_owned())
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert project inspection outcomes"
)]
mod tests {
    use std::path::PathBuf;

    use kova_config::KovaPaths;
    use tempfile::TempDir;

    use super::{
        BuildSystemKind, NodePackageManager, PUBSPEC_MARKER, Project, ProjectError,
        ProjectMetadata, is_monorepo,
    };

    fn isolated_paths(temp: &TempDir) -> KovaPaths {
        KovaPaths::from_roots(
            temp.path().join("config"),
            temp.path().join("data"),
            temp.path().join("cache"),
        )
        .expect("isolated temp paths are absolute")
    }

    #[test]
    fn detects_gradle_maven_mixed_and_unknown_projects() {
        let temp = TempDir::new().expect("temp dir");

        let unknown_dir = temp.path().join("plain");
        std::fs::create_dir_all(&unknown_dir).expect("plain dir");
        assert_eq!(
            BuildSystemKind::detect(&unknown_dir),
            BuildSystemKind::Unknown
        );

        let gradle_dir = temp.path().join("gradle-app");
        std::fs::create_dir_all(&gradle_dir).expect("gradle dir");
        std::fs::write(gradle_dir.join("build.gradle.kts"), "").expect("build.gradle.kts");
        assert_eq!(
            BuildSystemKind::detect(&gradle_dir),
            BuildSystemKind::Gradle
        );

        let maven_dir = temp.path().join("maven-app");
        std::fs::create_dir_all(&maven_dir).expect("maven dir");
        std::fs::write(maven_dir.join("pom.xml"), "<project/>").expect("pom.xml");
        assert_eq!(BuildSystemKind::detect(&maven_dir), BuildSystemKind::Maven);

        let mixed_dir = temp.path().join("mixed-app");
        std::fs::create_dir_all(&mixed_dir).expect("mixed dir");
        std::fs::write(mixed_dir.join("gradlew"), "").expect("gradlew");
        std::fs::write(mixed_dir.join("pom.xml"), "<project/>").expect("pom.xml");
        assert_eq!(BuildSystemKind::detect(&mixed_dir), BuildSystemKind::Mixed);

        let cargo_dir = temp.path().join("cargo-app");
        std::fs::create_dir_all(&cargo_dir).expect("cargo dir");
        std::fs::write(cargo_dir.join("Cargo.toml"), "[package]\nname = \"app\"\n")
            .expect("Cargo.toml");
        assert_eq!(BuildSystemKind::detect(&cargo_dir), BuildSystemKind::Cargo);

        let dart_dir = temp.path().join("dart-app");
        std::fs::create_dir_all(&dart_dir).expect("dart dir");
        std::fs::write(
            dart_dir.join(PUBSPEC_MARKER),
            "name: plain_package\ndependencies:\n  http: ^1.0.0\n",
        )
        .expect("Dart pubspec");
        assert_eq!(BuildSystemKind::detect(&dart_dir), BuildSystemKind::Dart);

        let flutter_dir = temp.path().join("flutter-app");
        std::fs::create_dir_all(&flutter_dir).expect("flutter dir");
        std::fs::write(
            flutter_dir.join(PUBSPEC_MARKER),
            "name: flutter_app\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .expect("Flutter pubspec");
        assert_eq!(
            BuildSystemKind::detect(&flutter_dir),
            BuildSystemKind::Flutter
        );
    }

    #[test]
    fn inspect_populates_metadata_without_creating_files() {
        let omarchy = TempDir::new().expect("omarchy dir");
        let project = TempDir::new().expect("project dir");
        let paths = isolated_paths(&omarchy);

        let root = project.path().join("my-service");
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::write(root.join("build.gradle.kts"), "").expect("gradle file");
        std::fs::write(root.join("kova.toml"), "schema = 1\n").expect("kova.toml");

        let meta = ProjectMetadata::inspect(&root, &paths).expect("inspect succeeds");
        assert_eq!(meta.name, "my-service");
        assert_eq!(meta.build_system, BuildSystemKind::Gradle);
        assert!(meta.has_kova_toml);
        assert_eq!(meta.kova_toml_path, meta.root.join("kova.toml"));
        assert_eq!(meta.workspace_hash.len(), 32);
        assert_eq!(
            meta.cache_dir,
            paths.workspaces_cache_dir().join(&meta.workspace_hash)
        );
        assert!(
            !meta.cache_dir.exists(),
            "inspect must be strictly read-only"
        );
        assert!(!meta.root.join(".idea").exists());
        assert!(!meta.root.join(".kova").exists());
    }

    #[test]
    fn inspect_rejects_missing_and_file_paths() {
        let omarchy = TempDir::new().expect("omarchy dir");
        let project = TempDir::new().expect("project dir");
        let paths = isolated_paths(&omarchy);

        let missing = project.path().join("does-not-exist");
        assert!(matches!(
            ProjectMetadata::inspect(&missing, &paths),
            Err(ProjectError::NotFound { .. })
        ));

        let file_path = project.path().join("file.txt");
        std::fs::write(&file_path, "hello").expect("write file");
        assert!(matches!(
            ProjectMetadata::inspect(&file_path, &paths),
            Err(ProjectError::NotADirectory { .. })
        ));
    }

    #[test]
    fn project_open_and_save_session_leave_project_root_clean() {
        let omarchy = TempDir::new().expect("omarchy dir");
        let project_dir = TempDir::new().expect("project dir");
        let paths = isolated_paths(&omarchy);

        std::fs::create_dir_all(project_dir.path().join("src")).expect("src");
        std::fs::write(project_dir.path().join("pom.xml"), "<project/>").expect("pom");
        std::fs::write(project_dir.path().join("src/App.java"), "class App {}").expect("App.java");

        let mut project = Project::open(project_dir.path(), &paths).expect("open project");
        assert_eq!(project.metadata.build_system, BuildSystemKind::Maven);
        assert_eq!(project.tree.file_count(), 2);
        assert_eq!(project.session.open_tabs.len(), 0);

        project
            .session
            .open_or_focus_tab(crate::project::OpenTabState::new(PathBuf::from(
                "src/App.java",
            )));
        let saved = project.save_session(&paths).expect("save session");
        assert!(saved.is_file());
        assert!(saved.starts_with(paths.workspaces_cache_dir()));
        assert!(!project_dir.path().join(".idea").exists());
        assert!(!project_dir.path().join(".kova").exists());
    }

    #[test]
    fn detects_react_and_node_projects() {
        let temp = TempDir::new().expect("temp dir");

        // React via dependencies
        let react_dir = temp.path().join("ccp-front");
        std::fs::create_dir_all(&react_dir).expect("react dir");
        std::fs::write(
            react_dir.join("package.json"),
            r#"{"name":"ccp-front","dependencies":{"react":"^18.3.1","react-dom":"^18.3.1"}}"#,
        )
        .expect("package.json");
        assert_eq!(BuildSystemKind::detect(&react_dir), BuildSystemKind::React);

        // Next.js project
        let next_dir = temp.path().join("next-app");
        std::fs::create_dir_all(&next_dir).expect("next dir");
        std::fs::write(
            next_dir.join("package.json"),
            r#"{"name":"next-app","dependencies":{"next":"15.0.0"}}"#,
        )
        .expect("next package.json");
        std::fs::write(next_dir.join("next.config.mjs"), "export default {};\n")
            .expect("next.config.mjs");
        assert_eq!(BuildSystemKind::detect(&next_dir), BuildSystemKind::React);

        // Vite + React via devDependencies / peerDependencies
        let vite_react_dir = temp.path().join("vite-react");
        std::fs::create_dir_all(&vite_react_dir).expect("vite-react dir");
        std::fs::write(
            vite_react_dir.join("package.json"),
            r#"{"name":"ui-kit","peerDependencies":{"react":">=18"}}"#,
        )
        .expect("vite package.json");
        std::fs::write(
            vite_react_dir.join("vite.config.ts"),
            "export default {};\n",
        )
        .expect("vite.config.ts");
        assert_eq!(
            BuildSystemKind::detect(&vite_react_dir),
            BuildSystemKind::React
        );

        // Remix / Gatsby
        let remix_dir = temp.path().join("remix-app");
        std::fs::create_dir_all(&remix_dir).expect("remix dir");
        std::fs::write(
            remix_dir.join("package.json"),
            r#"{"name":"remix-app","devDependencies":{"@remix-run/react":"^2.0.0"}}"#,
        )
        .expect("remix package.json");
        assert_eq!(BuildSystemKind::detect(&remix_dir), BuildSystemKind::React);

        // Plain Node.js project without React
        let node_dir = temp.path().join("node-api");
        std::fs::create_dir_all(&node_dir).expect("node dir");
        std::fs::write(
            node_dir.join("package.json"),
            r#"{"name":"node-api","dependencies":{"express":"^4.19.0"}}"#,
        )
        .expect("node package.json");
        assert_eq!(BuildSystemKind::detect(&node_dir), BuildSystemKind::Node);

        // TypeScript / Vite config without package.json -> Node
        let ts_only = temp.path().join("ts-only");
        std::fs::create_dir_all(&ts_only).expect("ts-only dir");
        std::fs::write(ts_only.join("tsconfig.json"), "{}").expect("tsconfig");
        assert_eq!(BuildSystemKind::detect(&ts_only), BuildSystemKind::Node);

        let vite_only = temp.path().join("vite-only");
        std::fs::create_dir_all(&vite_only).expect("vite-only dir");
        std::fs::write(vite_only.join("vite.config.ts"), "export default {};\n")
            .expect("vite config");
        assert_eq!(BuildSystemKind::detect(&vite_only), BuildSystemKind::Node);
    }

    #[test]
    fn detects_node_package_managers_from_lockfiles_and_package_json() {
        let temp = TempDir::new().expect("temp dir");

        let empty_dir = temp.path().join("empty");
        std::fs::create_dir_all(&empty_dir).expect("empty dir");
        assert_eq!(NodePackageManager::detect(&empty_dir), None);

        let pnpm_dir = temp.path().join("pnpm-app");
        std::fs::create_dir_all(&pnpm_dir).expect("pnpm dir");
        std::fs::write(pnpm_dir.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")
            .expect("pnpm-lock");
        assert_eq!(
            NodePackageManager::detect(&pnpm_dir),
            Some(NodePackageManager::Pnpm)
        );
        assert_eq!(NodePackageManager::Pnpm.command_name(), "pnpm");

        let yarn_dir = temp.path().join("yarn-app");
        std::fs::create_dir_all(&yarn_dir).expect("yarn dir");
        std::fs::write(yarn_dir.join("yarn.lock"), "").expect("yarn.lock");
        assert_eq!(
            NodePackageManager::detect(&yarn_dir),
            Some(NodePackageManager::Yarn)
        );
        assert_eq!(NodePackageManager::Yarn.command_name(), "yarn");

        let bun_dir = temp.path().join("bun-app");
        std::fs::create_dir_all(&bun_dir).expect("bun dir");
        std::fs::write(bun_dir.join("bun.lock"), "").expect("bun.lock");
        assert_eq!(
            NodePackageManager::detect(&bun_dir),
            Some(NodePackageManager::Bun)
        );
        assert_eq!(NodePackageManager::Bun.command_name(), "bun");

        let bun_bin_dir = temp.path().join("bun-bin-app");
        std::fs::create_dir_all(&bun_bin_dir).expect("bun-bin dir");
        std::fs::write(bun_bin_dir.join("bun.lockb"), "").expect("bun.lockb");
        assert_eq!(
            NodePackageManager::detect(&bun_bin_dir),
            Some(NodePackageManager::Bun)
        );

        let npm_dir = temp.path().join("npm-app");
        std::fs::create_dir_all(&npm_dir).expect("npm dir");
        std::fs::write(npm_dir.join("package-lock.json"), "{}").expect("package-lock");
        assert_eq!(
            NodePackageManager::detect(&npm_dir),
            Some(NodePackageManager::Npm)
        );
        assert_eq!(NodePackageManager::Npm.command_name(), "npm");

        // packageManager field in package.json (no lockfile)
        let field_dir = temp.path().join("corepack-pnpm");
        std::fs::create_dir_all(&field_dir).expect("field dir");
        std::fs::write(
            field_dir.join("package.json"),
            r#"{"name":"app","packageManager":"pnpm@9.12.0"}"#,
        )
        .expect("package.json");
        assert_eq!(
            NodePackageManager::detect(&field_dir),
            Some(NodePackageManager::Pnpm)
        );

        // Fallback to npm when only package.json exists
        let fallback_dir = temp.path().join("plain-pkg");
        std::fs::create_dir_all(&fallback_dir).expect("fallback dir");
        std::fs::write(fallback_dir.join("package.json"), r#"{"name":"plain"}"#)
            .expect("package.json");
        assert_eq!(
            NodePackageManager::detect(&fallback_dir),
            Some(NodePackageManager::Npm)
        );
    }

    #[test]
    fn detects_monorepo_and_react_in_workspaces_without_scanning_node_modules() {
        let temp = TempDir::new().expect("temp dir");

        // pnpm-workspace.yaml monorepo with React in apps/web
        let pnpm_mono = temp.path().join("pnpm-mono");
        std::fs::create_dir_all(pnpm_mono.join("apps/web")).expect("apps/web");
        std::fs::write(
            pnpm_mono.join("pnpm-workspace.yaml"),
            "packages:\n  - 'apps/*'\n  - 'packages/*'\n",
        )
        .expect("pnpm-workspace.yaml");
        std::fs::write(pnpm_mono.join("package.json"), r#"{"name":"mono-root"}"#)
            .expect("root pkg");
        std::fs::write(
            pnpm_mono.join("apps/web/package.json"),
            r#"{"name":"web","dependencies":{"react":"^19.0.0"}}"#,
        )
        .expect("web pkg");
        assert!(is_monorepo(&pnpm_mono));
        assert_eq!(BuildSystemKind::detect(&pnpm_mono), BuildSystemKind::React);

        // package.json workspaces array with React in packages/ui
        let npm_mono = temp.path().join("npm-mono");
        std::fs::create_dir_all(npm_mono.join("packages/ui")).expect("packages/ui");
        std::fs::write(
            npm_mono.join("package.json"),
            r#"{"name":"mono","workspaces":["packages/*"]}"#,
        )
        .expect("root pkg");
        std::fs::write(
            npm_mono.join("packages/ui/package.json"),
            r#"{"name":"ui","dependencies":{"react-dom":"^19.0.0"}}"#,
        )
        .expect("ui pkg");
        assert!(is_monorepo(&npm_mono));
        assert_eq!(BuildSystemKind::detect(&npm_mono), BuildSystemKind::React);

        // turbo.json / nx.json monorepo markers without React -> Node
        let turbo_mono = temp.path().join("turbo-mono");
        std::fs::create_dir_all(&turbo_mono).expect("turbo dir");
        std::fs::write(turbo_mono.join("turbo.json"), "{}").expect("turbo.json");
        std::fs::write(turbo_mono.join("package.json"), r#"{"name":"turbo"}"#).expect("pkg");
        assert!(is_monorepo(&turbo_mono));
        assert_eq!(BuildSystemKind::detect(&turbo_mono), BuildSystemKind::Node);

        // Plain Node project with node_modules/react must NOT be misclassified as React
        let plain_node = temp.path().join("plain-with-node-modules");
        std::fs::create_dir_all(plain_node.join("node_modules/react")).expect("node_modules");
        std::fs::write(plain_node.join("package.json"), r#"{"name":"server"}"#).expect("pkg");
        std::fs::write(
            plain_node.join("node_modules/react/package.json"),
            r#"{"name":"react","dependencies":{"react":"^18.0.0"}}"#,
        )
        .expect("nm pkg");
        assert!(!is_monorepo(&plain_node));
        assert_eq!(BuildSystemKind::detect(&plain_node), BuildSystemKind::Node);
    }

    #[test]
    fn preserves_jvm_cargo_and_flutter_priority_over_package_json() {
        let temp = TempDir::new().expect("temp dir");
        let react_pkg = r#"{"name":"web","dependencies":{"react":"^18.3.0"}}"#;

        let maven_dir = temp.path().join("maven-with-frontend");
        std::fs::create_dir_all(&maven_dir).expect("maven dir");
        std::fs::write(maven_dir.join("pom.xml"), "<project/>").expect("pom.xml");
        std::fs::write(maven_dir.join("package.json"), react_pkg).expect("pkg");
        assert_eq!(BuildSystemKind::detect(&maven_dir), BuildSystemKind::Maven);

        let gradle_dir = temp.path().join("gradle-with-frontend");
        std::fs::create_dir_all(&gradle_dir).expect("gradle dir");
        std::fs::write(gradle_dir.join("build.gradle.kts"), "").expect("gradle");
        std::fs::write(gradle_dir.join("package.json"), react_pkg).expect("pkg");
        assert_eq!(
            BuildSystemKind::detect(&gradle_dir),
            BuildSystemKind::Gradle
        );

        let cargo_dir = temp.path().join("cargo-with-frontend");
        std::fs::create_dir_all(&cargo_dir).expect("cargo dir");
        std::fs::write(cargo_dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").expect("cargo");
        std::fs::write(cargo_dir.join("package.json"), react_pkg).expect("pkg");
        assert_eq!(BuildSystemKind::detect(&cargo_dir), BuildSystemKind::Cargo);

        let flutter_dir = temp.path().join("flutter-with-pkg");
        std::fs::create_dir_all(&flutter_dir).expect("flutter dir");
        std::fs::write(
            flutter_dir.join(PUBSPEC_MARKER),
            "name: app\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .expect("pubspec");
        std::fs::write(flutter_dir.join("package.json"), react_pkg).expect("pkg");
        assert_eq!(
            BuildSystemKind::detect(&flutter_dir),
            BuildSystemKind::Flutter
        );
    }

    #[test]
    fn inspect_populates_node_package_manager_and_monorepo() {
        let omarchy = TempDir::new().expect("omarchy dir");
        let project = TempDir::new().expect("project dir");
        let paths = isolated_paths(&omarchy);

        let root = project.path().join("ccp-front");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"ccp-front","dependencies":{"react":"^18.3.0"},"workspaces":["packages/*"]}"#,
        )
        .expect("package.json");
        std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").expect("lock");

        let meta = ProjectMetadata::inspect(&root, &paths).expect("inspect succeeds");
        assert_eq!(meta.build_system, BuildSystemKind::React);
        assert_eq!(meta.node_package_manager, Some(NodePackageManager::Pnpm));
        assert!(meta.is_monorepo);
    }
}
