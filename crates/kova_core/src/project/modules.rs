//! Full-stack / monorepo sub-project (module) discovery (`KOVA-138`).
//!
//! Discovers independent technology modules inside a single repository (for example
//! `backend/` JVM + `storefront/` React + `mobile/` Flutter) up to two directory levels
//! deep, with optional explicit overrides from `kova.toml` (`[[modules]]`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use kova_config::WorkspaceModuleConfig;
use serde::{Deserialize, Serialize};

use super::BuildSystemKind;
use super::session::is_safe_relative_path;

/// Maximum directory depth scanned during automatic monorepo module discovery.
const MAX_DISCOVERY_DEPTH: usize = 2;

/// Maximum number of modules returned to keep UI and LSP fan-out bounded.
const MAX_DISCOVERED_MODULES: usize = 32;

/// Directory names skipped during automatic module discovery.
const IGNORED_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".next",
    ".nuxt",
    ".turbo",
    ".cache",
    ".gradle",
    ".mvn",
    ".dart_tool",
    ".worktrees",
    ".idea",
    ".vscode",
    ".venv",
    "target",
    "build",
    "dist",
    "out",
    "coverage",
    "vendor",
    "Pods",
    "__pycache__",
    "docs",
    "scripts",
];

/// High-level architectural role of a discovered workspace module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleRole {
    /// Backend service / API (typically JVM, Rust, or API-named Node service).
    Backend,
    /// Web storefront / frontend SPA (typically React / Next.js / Vite).
    Frontend,
    /// Mobile application (typically Flutter / Dart or mobile-named app).
    Mobile,
    /// Shared library / SDK / packages module.
    Library,
    /// General-purpose module without a specific layer classification.
    Other,
}

impl ModuleRole {
    /// Human-readable short label for UI badges and tooltips.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Backend => "Backend",
            Self::Frontend => "Frontend",
            Self::Mobile => "Mobile",
            Self::Library => "Library",
            Self::Other => "Module",
        }
    }

    const fn sort_rank(self) -> u8 {
        match self {
            Self::Backend => 0,
            Self::Frontend => 1,
            Self::Mobile => 2,
            Self::Library => 3,
            Self::Other => 4,
        }
    }
}

/// Discovered or configured sub-project module within a repository/worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceModule {
    /// Display name shown in layer filter pills and Run configurations.
    pub name: String,
    /// Path relative to the repository/worktree root (for example `backend` or `apps/web`).
    pub relative_path: PathBuf,
    /// Absolute path to the module root directory.
    pub root: PathBuf,
    /// Detected (or overridden) build system / stack for this module.
    pub build_system: BuildSystemKind,
    /// Inferred architectural role (`Backend`, `Frontend`, `Mobile`, `Library`, `Other`).
    pub role: ModuleRole,
}

impl WorkspaceModule {
    /// Short human-readable stack label for badges and tooltips.
    #[must_use]
    pub const fn stack_label(&self) -> &'static str {
        stack_label_for_build_system(self.build_system)
    }
}

/// Maps a [`BuildSystemKind`] to its compact stack label (`JVM`, `React`, `Flutter`, etc.).
#[must_use]
pub const fn stack_label_for_build_system(kind: BuildSystemKind) -> &'static str {
    match kind {
        BuildSystemKind::Gradle | BuildSystemKind::Maven | BuildSystemKind::Mixed => "JVM",
        BuildSystemKind::React => "React",
        BuildSystemKind::Node => "Node",
        BuildSystemKind::Flutter => "Flutter",
        BuildSystemKind::Dart => "Dart",
        BuildSystemKind::Cargo => "Rust",
        BuildSystemKind::Unknown => "Other",
    }
}

/// Returns the distinct stack labels present across `modules` in deterministic order.
#[must_use]
pub fn distinct_module_stacks(modules: &[WorkspaceModule]) -> Vec<&'static str> {
    let mut seen = Vec::new();
    for module in modules {
        let label = module.stack_label();
        if label != "Other" && !seen.contains(&label) {
            seen.push(label);
        }
    }
    seen
}

/// Discovers monorepo / full-stack sub-project modules under `root`.
///
/// Explicit `[[modules]]` entries from `kova.toml` take precedence and preserve their
/// declared order. Automatic discovery scans subdirectories up to 2 levels deep and stops
/// descending into any directory that already contains a build manifest (so e.g.
/// `mobile/android/build.gradle` inside a Flutter app is not duplicated as a JVM module).
#[must_use]
pub fn discover_workspace_modules(
    root: &Path,
    configured: &[WorkspaceModuleConfig],
) -> Vec<WorkspaceModule> {
    let mut modules = Vec::new();
    let mut seen_rel: HashSet<PathBuf> = HashSet::new();

    // 1. Explicit `[[modules]]` from `kova.toml`.
    for entry in configured {
        if modules.len() >= MAX_DISCOVERED_MODULES {
            break;
        }
        let trimmed = entry.path.trim().trim_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let rel = if trimmed == "." {
            PathBuf::new()
        } else {
            let candidate = PathBuf::from(trimmed);
            if !is_safe_relative_path(&candidate) {
                continue;
            }
            candidate
        };
        let abs = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel)
        };
        if !abs.is_dir() || !seen_rel.insert(rel.clone()) {
            continue;
        }
        let build_system = entry
            .stack
            .as_deref()
            .and_then(parse_stack_hint)
            .unwrap_or_else(|| BuildSystemKind::detect(&abs));
        let name = if entry.name.trim().is_empty() {
            default_module_name(&rel, root)
        } else {
            entry.name.trim().to_string()
        };
        let role = infer_module_role(&name, &rel, build_system);
        modules.push(WorkspaceModule {
            name,
            relative_path: rel,
            root: abs,
            build_system,
            role,
        });
    }

    // 2. Auto-discover subdirectories up to `MAX_DISCOVERY_DEPTH`.
    let mut discovered = Vec::new();
    scan_dir_for_modules(root, root, 0, &seen_rel, &mut discovered);

    discovered.sort_by(|a, b| {
        a.role
            .sort_rank()
            .cmp(&b.role.sort_rank())
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.relative_path.cmp(&b.relative_path))
    });

    for module in discovered {
        if modules.len() >= MAX_DISCOVERED_MODULES {
            break;
        }
        if seen_rel.insert(module.relative_path.clone()) {
            modules.push(module);
        }
    }

    modules
}

/// Walks upward from `file_path`'s parent up to `project_root` (inclusive) and returns the
/// nearest directory containing any of `markers`. Falls back to `project_root` when no
/// matching sub-module directory is found.
///
/// Used to scope language servers (for example `typescript-language-server` to `storefront/`
/// or `dart language-server` to `mobile/`) inside full-stack monorepos (`KOVA-139`).
#[must_use]
pub fn resolve_module_root_for_markers(
    project_root: &Path,
    file_path: &Path,
    markers: &[&str],
) -> PathBuf {
    let mut cursor = if file_path.is_dir() {
        Some(file_path)
    } else {
        file_path.parent()
    };

    while let Some(dir) = cursor {
        if !dir.starts_with(project_root) {
            break;
        }
        if markers.iter().any(|marker| dir.join(marker).is_file()) {
            return dir.to_path_buf();
        }
        if dir == project_root {
            break;
        }
        cursor = dir.parent();
    }

    project_root.to_path_buf()
}

/// Resolves the JVM module root for `jdt.ls` within `project_root` (`KOVA-139`).
///
/// When `project_root` itself is a Gradle/Maven project, returns `project_root` directly.
/// In a full-stack monorepo where the root has no JVM build manifest (for example
/// `backend/pom.xml` + `storefront/package.json`), returns the first discovered JVM module's
/// root directory so `jdt.ls` indexes only the backend module.
#[must_use]
pub fn resolve_jvm_module_root(
    project_root: &Path,
    configured: &[WorkspaceModuleConfig],
) -> PathBuf {
    if matches!(
        BuildSystemKind::detect(project_root),
        BuildSystemKind::Gradle | BuildSystemKind::Maven | BuildSystemKind::Mixed
    ) {
        return project_root.to_path_buf();
    }
    let modules = discover_workspace_modules(project_root, configured);
    modules
        .into_iter()
        .find(|m| {
            matches!(
                m.build_system,
                BuildSystemKind::Gradle | BuildSystemKind::Maven | BuildSystemKind::Mixed
            )
        })
        .map_or_else(|| project_root.to_path_buf(), |m| m.root)
}

/// Finds the deepest [`WorkspaceModule`] that contains `file_path`.
///
/// Supports both absolute paths (matched against [`WorkspaceModule::root`]) and
/// workspace-relative paths (matched against [`WorkspaceModule::relative_path`]).
#[must_use]
pub fn module_for_path<'a>(
    modules: &'a [WorkspaceModule],
    file_path: &Path,
) -> Option<&'a WorkspaceModule> {
    let mut best: Option<(&'a WorkspaceModule, usize)> = None;

    for module in modules {
        let matched_depth = if file_path.is_absolute() {
            file_path
                .starts_with(&module.root)
                .then(|| module.root.components().count())
        } else if module.relative_path.as_os_str().is_empty() {
            Some(0)
        } else {
            file_path
                .starts_with(&module.relative_path)
                .then(|| module.relative_path.components().count())
        };

        if let Some(depth) = matched_depth
            && best.is_none_or(|(_, best_depth)| depth > best_depth)
        {
            best = Some((module, depth));
        }
    }

    best.map(|(module, _)| module)
}

fn scan_dir_for_modules(
    workspace_root: &Path,
    dir: &Path,
    depth: usize,
    configured_rel: &HashSet<PathBuf>,
    out: &mut Vec<WorkspaceModule>,
) {
    if depth >= MAX_DISCOVERY_DEPTH || out.len() >= MAX_DISCOVERED_MODULES {
        return;
    }

    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };

    let mut subdirs: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_dir() {
                return None;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') || IGNORED_DIRS.contains(&name_str.as_ref()) {
                return None;
            }
            Some(entry.path())
        })
        .collect();
    subdirs.sort();

    for subdir in subdirs {
        if out.len() >= MAX_DISCOVERED_MODULES {
            break;
        }
        let Ok(rel) = subdir.strip_prefix(workspace_root) else {
            continue;
        };
        let rel_buf = rel.to_path_buf();
        if configured_rel.contains(&rel_buf) {
            // Respect explicit configuration and do not descend inside it.
            continue;
        }

        let detected = BuildSystemKind::detect(&subdir);
        if detected != BuildSystemKind::Unknown {
            let name = default_module_name(&rel_buf, workspace_root);
            let role = infer_module_role(&name, &rel_buf, detected);
            out.push(WorkspaceModule {
                name,
                relative_path: rel_buf,
                root: subdir,
                build_system: detected,
                role,
            });
            // Stop descending once a module root is detected (prevents e.g. `mobile/android`
            // from being reported as a separate Gradle module under a Flutter module).
            continue;
        }

        scan_dir_for_modules(workspace_root, &subdir, depth + 1, configured_rel, out);
    }
}

fn default_module_name(rel: &Path, workspace_root: &Path) -> String {
    rel.file_name()
        .or_else(|| workspace_root.file_name())
        .and_then(|n| n.to_str())
        .map_or_else(|| "module".to_string(), str::to_string)
}

fn parse_stack_hint(hint: &str) -> Option<BuildSystemKind> {
    match hint.trim().to_ascii_lowercase().as_str() {
        "gradle" | "jvm" | "java" | "kotlin" => Some(BuildSystemKind::Gradle),
        "maven" => Some(BuildSystemKind::Maven),
        "cargo" | "rust" => Some(BuildSystemKind::Cargo),
        "flutter" => Some(BuildSystemKind::Flutter),
        "dart" => Some(BuildSystemKind::Dart),
        "react" | "next" | "nextjs" | "vite" => Some(BuildSystemKind::React),
        "node" | "ts" | "typescript" | "js" | "javascript" => Some(BuildSystemKind::Node),
        "mixed" => Some(BuildSystemKind::Mixed),
        _ => None,
    }
}

fn infer_module_role(name: &str, rel: &Path, build_system: BuildSystemKind) -> ModuleRole {
    let lower_name = name.to_ascii_lowercase();
    let lower_path = rel.to_string_lossy().to_ascii_lowercase();

    if matches!(
        build_system,
        BuildSystemKind::Flutter | BuildSystemKind::Dart
    ) || lower_name.contains("mobile")
        || lower_name.contains("ios")
        || lower_name.contains("android")
    {
        return ModuleRole::Mobile;
    }

    if lower_name.contains("storefront")
        || lower_name.contains("frontend")
        || lower_name.contains("web")
        || lower_name.contains("client")
        || lower_name.contains("admin")
        || lower_name.contains("portal")
        || lower_name.contains("ui")
        || build_system == BuildSystemKind::React
    {
        return ModuleRole::Frontend;
    }

    if lower_name.contains("backend")
        || lower_name.contains("api")
        || lower_name.contains("server")
        || lower_name.contains("service")
        || lower_path.starts_with("services/")
        || matches!(
            build_system,
            BuildSystemKind::Gradle
                | BuildSystemKind::Maven
                | BuildSystemKind::Mixed
                | BuildSystemKind::Cargo
        )
    {
        return ModuleRole::Backend;
    }

    if lower_name.contains("lib")
        || lower_name.contains("shared")
        || lower_name.contains("common")
        || lower_name.contains("core")
        || lower_path.starts_with("packages/")
        || lower_path.starts_with("libs/")
    {
        return ModuleRole::Library;
    }

    ModuleRole::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "kova_modules_test_{label}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn discovers_full_stack_monorepo_and_skips_nested_flutter_android() {
        let root = unique_temp_dir("fullstack");
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("backend/pom.xml"), "<project/>").unwrap();

        std::fs::create_dir_all(root.join("storefront")).unwrap();
        std::fs::write(
            root.join("storefront/package.json"),
            r#"{"name":"storefront","dependencies":{"react":"^19.0.0"}}"#,
        )
        .unwrap();

        std::fs::create_dir_all(root.join("mobile/android")).unwrap();
        std::fs::write(
            root.join("mobile/pubspec.yaml"),
            "name: app\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        std::fs::write(root.join("mobile/android/build.gradle"), "plugins {}").unwrap();

        // Ignored dir should not be scanned.
        std::fs::create_dir_all(root.join("node_modules/fake")).unwrap();
        std::fs::write(root.join("node_modules/fake/package.json"), "{}").unwrap();

        let modules = discover_workspace_modules(&root, &[]);
        assert_eq!(modules.len(), 3);
        assert_eq!(modules[0].name, "backend");
        assert_eq!(modules[0].build_system, BuildSystemKind::Maven);
        assert_eq!(modules[0].role, ModuleRole::Backend);

        assert_eq!(modules[1].name, "storefront");
        assert_eq!(modules[1].build_system, BuildSystemKind::React);
        assert_eq!(modules[1].role, ModuleRole::Frontend);

        assert_eq!(modules[2].name, "mobile");
        assert_eq!(modules[2].build_system, BuildSystemKind::Flutter);
        assert_eq!(modules[2].role, ModuleRole::Mobile);

        assert_eq!(
            distinct_module_stacks(&modules),
            vec!["JVM", "React", "Flutter"]
        );

        let java_file = root.join("backend/src/Main.java");
        assert_eq!(
            module_for_path(&modules, &java_file).map(|m| m.name.as_str()),
            Some("backend")
        );
        assert_eq!(
            module_for_path(&modules, Path::new("storefront/src/App.tsx")).map(|m| m.name.as_str()),
            Some("storefront")
        );
        assert!(module_for_path(&modules, &root.join("README.md")).is_none());

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn discovers_depth_two_monorepo_modules_and_applies_config_overrides() {
        let root = unique_temp_dir("depth2");
        std::fs::create_dir_all(root.join("apps/web")).unwrap();
        std::fs::write(
            root.join("apps/web/package.json"),
            r#"{"dependencies":{"next":"15.0.0"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("services/orders")).unwrap();
        std::fs::write(root.join("services/orders/build.gradle.kts"), "").unwrap();

        let overrides = vec![WorkspaceModuleConfig {
            name: "Orders API".to_string(),
            path: "services/orders".to_string(),
            stack: Some("gradle".to_string()),
        }];

        let modules = discover_workspace_modules(&root, &overrides);
        assert_eq!(modules.len(), 2);
        assert_eq!(modules[0].name, "Orders API");
        assert_eq!(modules[0].relative_path, PathBuf::from("services/orders"));
        assert_eq!(modules[1].name, "web");
        assert_eq!(modules[1].relative_path, PathBuf::from("apps/web"));
        assert_eq!(modules[1].build_system, BuildSystemKind::React);

        drop(std::fs::remove_dir_all(&root));
    }
}
