//! Node.js toolchain discovery, `typescript-language-server` resolution, and Omakase
//! on-demand installation (`KOVA-125`).
//!
//! macOS `.app` bundles launched from Finder/Spotlight inherit a minimal `PATH`
//! (`/usr/bin:/bin:/usr/sbin:/sbin`) that omits Homebrew, nvm, fnm, Volta, asdf, and mise.
//! This module discovers Node/npm bin directories across those managers, resolves
//! `typescript-language-server` with strict priority (project-local → Omakase cache →
//! system/manager), locates the project's `tsserver.js`, and builds an augmented `PATH`
//! so `#!/usr/bin/env node` always resolves `node`.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use kova_config::KovaPaths;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::error::ToolchainError;

/// Maximum number of parent directories searched above `project_root` for monorepo
/// `node_modules/.bin/typescript-language-server` and `node_modules/typescript/lib/tsserver.js`.
pub const MAX_MONOREPO_PARENT_LEVELS: usize = 3;

/// Environment variable overriding the path to `js-debug`'s `dapDebugServer.js` (`KOVA-131`).
pub const JS_DEBUG_PATH_ENV: &str = "KOVA_JS_DEBUG_PATH";

const TS_LANGUAGE_SERVER_BIN: &str = "typescript-language-server";
const JS_DEBUG_SERVER_SCRIPT: &str = "dapDebugServer.js";
const VSCODE_JS_DEBUG_PREFIX: &str = "ms-vscode.js-debug-";
const VSCODE_JS_DEBUG_COMPANION_PREFIX: &str = "ms-vscode.js-debug-companion";
const NODE_BIN: &str = "node";
const NPM_BIN: &str = "npm";
const BIOME_BIN: &str = "biome";
const PRETTIER_BIN: &str = "prettier";
const ESLINT_BIN: &str = "eslint";

const BIOME_CONFIG_FILES: &[&str] = &["biome.json", "biome.jsonc"];

const PRETTIER_CONFIG_FILES: &[&str] = &[
    ".prettierrc",
    ".prettierrc.json",
    ".prettierrc.yml",
    ".prettierrc.yaml",
    ".prettierrc.js",
    ".prettierrc.cjs",
    ".prettierrc.mjs",
    "prettier.config.js",
    "prettier.config.cjs",
    "prettier.config.mjs",
    "prettier.config.ts",
    "prettier.config.mts",
    "prettier.config.cts",
];

const ESLINT_CONFIG_FILES: &[&str] = &[
    "eslint.config.js",
    "eslint.config.mjs",
    "eslint.config.cjs",
    "eslint.config.ts",
    "eslint.config.mts",
    "eslint.config.cts",
    ".eslintrc",
    ".eslintrc.js",
    ".eslintrc.cjs",
    ".eslintrc.yaml",
    ".eslintrc.yml",
    ".eslintrc.json",
];

/// Supported JavaScript/TypeScript project formatter and linter tools (`KOVA-129`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeJsToolKind {
    /// Biome (`biome.json` / `biome.jsonc` + `node_modules/.bin/biome`).
    Biome,
    /// Prettier (`.prettierrc*` / `prettier.config.*` / `package.json#prettier` + `node_modules/.bin/prettier`).
    Prettier,
    /// `ESLint` (`eslint.config.*` / `.eslintrc*` / `package.json#eslintConfig` + `node_modules/.bin/eslint`).
    Eslint,
}

impl NodeJsToolKind {
    /// Executable name in `node_modules/.bin`.
    #[must_use]
    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::Biome => BIOME_BIN,
            Self::Prettier => PRETTIER_BIN,
            Self::Eslint => ESLINT_BIN,
        }
    }

    /// Human-readable display name for UI labels and notices.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Biome => "Biome",
            Self::Prettier => "Prettier",
            Self::Eslint => "ESLint",
        }
    }
}

/// Resolved local JS/TS tool binary, configuration file, and augmented `PATH` (`KOVA-129`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredJsTool {
    /// Which tool was discovered.
    pub kind: NodeJsToolKind,
    /// Absolute path to the local `node_modules/.bin/<tool>` executable.
    pub binary: PathBuf,
    /// Path to the discovered configuration file (or `package.json` when configured inline).
    pub config_path: PathBuf,
    /// Directory containing `config_path` (used as working directory when invoking the tool).
    pub config_dir: PathBuf,
    /// Deduplicated `PATH` containing discovered Node bin dirs so `#!/usr/bin/env node` resolves.
    pub augmented_path: OsString,
}

/// Discovered Biome, Prettier, and `ESLint` installations for a JS/TS project (`KOVA-129`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JsProjectTools {
    /// Local Biome installation, if both config and `node_modules/.bin/biome` exist.
    pub biome: Option<DiscoveredJsTool>,
    /// Local Prettier installation, if both config and `node_modules/.bin/prettier` exist.
    pub prettier: Option<DiscoveredJsTool>,
    /// Local `ESLint` installation, if both config and `node_modules/.bin/eslint` exist.
    pub eslint: Option<DiscoveredJsTool>,
}

static OMAKASE_TS_LSP_INSTALL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Origin of a resolved `typescript-language-server` executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsLanguageServerSource {
    /// Resolved from `node_modules/.bin` inside the project or an enclosing monorepo.
    ProjectLocal,
    /// Resolved from Kova's Omakase cache (`<cache_dir>/tools/ts-lsp`).
    OmakaseCache,
    /// Resolved from `$PATH`, `extra_bin_dirs`, or a Node version manager / Homebrew directory.
    SystemPath,
}

/// Complete launch resolution for `typescript-language-server`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsLanguageServerResolution {
    /// Absolute path to the `typescript-language-server` executable.
    pub program: PathBuf,
    /// Where `program` was discovered.
    pub source: TsLanguageServerSource,
    /// Project- or monorepo-local `node_modules/typescript/lib/tsserver.js`, if found.
    pub tsserver_path: Option<PathBuf>,
    /// Directory containing the resolved `node` executable, if found.
    pub node_bin_dir: Option<PathBuf>,
    /// Deduplicated `PATH` ensuring `#!/usr/bin/env node` resolves `node`.
    pub augmented_path: OsString,
}

/// Returns Kova's Omakase cache prefix directory for `typescript-language-server`:
/// `<cache_dir>/tools/ts-lsp`.
#[must_use]
pub fn omakase_ts_lsp_dir(paths: &KovaPaths) -> PathBuf {
    paths.cache_dir().join("tools").join("ts-lsp")
}

/// Origin of a resolved `js-debug` (`dapDebugServer.js`) installation (`KOVA-131`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsDebugSource {
    /// Resolved from [`JS_DEBUG_PATH_ENV`] (`KOVA_JS_DEBUG_PATH`).
    EnvVar,
    /// Resolved from Kova's Omakase cache (`<cache_dir>/tools/js-debug/src/dapDebugServer.js`).
    OmakaseCache,
    /// Resolved from project- or monorepo-local `node_modules`.
    ProjectLocal,
    /// Resolved from a VS Code extension directory (`~/.vscode/extensions/ms-vscode.js-debug-*`).
    VsCodeExtension,
}

/// Complete launch resolution for `js-debug` (`dapDebugServer.js`) (`KOVA-131`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsDebugResolution {
    /// Absolute path to `dapDebugServer.js`.
    pub server_script: PathBuf,
    /// Where `server_script` was discovered.
    pub source: JsDebugSource,
    /// Resolved `node` executable used to launch `dapDebugServer.js`, if found.
    pub node_program: Option<PathBuf>,
    /// Directory containing the resolved `node` executable, if found.
    pub node_bin_dir: Option<PathBuf>,
    /// Deduplicated `PATH` containing discovered Node bin dirs.
    pub augmented_path: OsString,
}

/// Returns Kova's Omakase cache directory for `js-debug`: `<cache_dir>/tools/js-debug` (`KOVA-131`).
#[must_use]
pub fn omakase_js_debug_dir(paths: &KovaPaths) -> PathBuf {
    paths.cache_dir().join("tools").join("js-debug")
}

/// Resolves `js-debug` (`dapDebugServer.js`) and the `node` runtime executable (`KOVA-131`).
///
/// Resolution priority:
/// 1. [`JS_DEBUG_PATH_ENV`] (`KOVA_JS_DEBUG_PATH`) environment variable
/// 2. Omakase cache `<cache_dir>/tools/js-debug/src/dapDebugServer.js`
/// 3. Project- or monorepo-local `node_modules` (up to [`MAX_MONOREPO_PARENT_LEVELS`] parents)
/// 4. VS Code extensions (`~/.vscode/extensions/ms-vscode.js-debug-*/src/dapDebugServer.js`,
///    highest semver first)
#[must_use]
pub fn resolve_js_debug(
    project_root: Option<&Path>,
    paths: &KovaPaths,
    extra_bin_dirs: &[PathBuf],
) -> Option<JsDebugResolution> {
    let env_override = std::env::var_os(JS_DEBUG_PATH_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let base_path = std::env::var_os("PATH");
    resolve_js_debug_with_env(
        project_root,
        paths,
        extra_bin_dirs,
        env_override.as_deref(),
        home.as_deref(),
        base_path.as_deref(),
    )
}

/// Deterministic, environment-injectable variant of [`resolve_js_debug`] for tests (`KOVA-131`).
#[must_use]
pub fn resolve_js_debug_with_env(
    project_root: Option<&Path>,
    paths: &KovaPaths,
    extra_bin_dirs: &[PathBuf],
    env_override: Option<&Path>,
    home: Option<&Path>,
    base_path: Option<&OsStr>,
) -> Option<JsDebugResolution> {
    let search_dirs = combined_node_bin_dirs(extra_bin_dirs, home, base_path);
    let node_bin_dir = find_bin_dir_for_executable(&search_dirs, NODE_BIN);
    let node_program = node_bin_dir
        .as_deref()
        .and_then(|dir| find_executable_in_dir(dir, NODE_BIN));
    let augmented_path = build_node_augmented_path(node_bin_dir.as_deref(), &search_dirs);

    let finish = |server_script: PathBuf, source: JsDebugSource| JsDebugResolution {
        server_script,
        source,
        node_program: node_program.clone(),
        node_bin_dir: node_bin_dir.clone(),
        augmented_path: augmented_path.clone(),
    };

    // Priority 1: KOVA_JS_DEBUG_PATH environment override
    if let Some(override_path) = env_override
        && let Some(script) = find_js_debug_script_at(override_path)
    {
        return Some(finish(script, JsDebugSource::EnvVar));
    }

    // Priority 2: Omakase cache (<cache_dir>/tools/js-debug/src/dapDebugServer.js)
    if let Some(script) = find_js_debug_script_at(&omakase_js_debug_dir(paths)) {
        return Some(finish(script, JsDebugSource::OmakaseCache));
    }

    // Priority 3: project- or monorepo-local node_modules
    if let Some(root) = project_root {
        for dir in candidate_monorepo_dirs(root) {
            for package_dir in [
                dir.join("node_modules").join("js-debug"),
                dir.join("node_modules").join("@vscode").join("js-debug"),
                dir.join("node_modules").join("vscode-js-debug"),
            ] {
                if let Some(script) = find_js_debug_script_at(&package_dir) {
                    return Some(finish(script, JsDebugSource::ProjectLocal));
                }
            }
        }
    }

    // Priority 4: VS Code extensions (~/.vscode/extensions/ms-vscode.js-debug-*/src/dapDebugServer.js)
    if let Some(home_dir) = home {
        for extensions_root in [
            home_dir.join(".vscode").join("extensions"),
            home_dir.join(".vscode-insiders").join("extensions"),
        ] {
            if let Some(script) = find_vscode_js_debug_extension(&extensions_root) {
                return Some(finish(script, JsDebugSource::VsCodeExtension));
            }
        }
    }

    None
}

fn find_js_debug_script_at(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    if !path.is_dir() {
        return None;
    }
    [
        path.join("src").join(JS_DEBUG_SERVER_SCRIPT),
        path.join("dist").join("src").join(JS_DEBUG_SERVER_SCRIPT),
        path.join(JS_DEBUG_SERVER_SCRIPT),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

fn find_vscode_js_debug_extension(extensions_root: &Path) -> Option<PathBuf> {
    let Ok(read_dir) = fs::read_dir(extensions_root) else {
        return None;
    };
    let mut candidates: Vec<((u64, u64, u64), String, PathBuf)> = Vec::new();
    for entry in read_dir.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if name_str.starts_with(VSCODE_JS_DEBUG_COMPANION_PREFIX) {
            continue;
        }
        let Some(version_str) = name_str.strip_prefix(VSCODE_JS_DEBUG_PREFIX) else {
            continue;
        };
        let semver = parse_node_semver(version_str).unwrap_or((0, 0, 0));
        if let Some(script) = find_js_debug_script_at(&entry.path()) {
            candidates.push((semver, name_str.to_owned(), script));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    candidates.into_iter().next().map(|(_, _, path)| path)
}

/// Discovers candidate Node/npm binary directories outside macOS `.app`'s default `PATH`.
///
/// Priority order (deduplicated):
/// 1. Current `$PATH` entries
/// 2. `~/.volta/bin`
/// 3. `~/.fnm/current/bin`, `~/.local/share/fnm/node-versions/*/installation/bin` (highest semver first),
///    `~/Library/Application Support/fnm/node-versions/*/installation/bin` (highest semver first)
/// 4. `~/.nvm/versions/node/*/bin` (highest semver first)
/// 5. `~/.asdf/shims`, `~/.mise/shims`
/// 6. `/opt/homebrew/bin`, `/usr/local/bin`
#[must_use]
pub fn discover_node_bin_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let base_path = std::env::var_os("PATH");
    discover_node_bin_dirs_with_path(home, base_path.as_deref())
}

/// Deterministic variant of [`discover_node_bin_dirs`] with an explicit `base_path` instead of
/// reading the process `PATH`.
#[must_use]
pub fn discover_node_bin_dirs_with_path(
    home: Option<&Path>,
    base_path: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();

    let mut push = |candidate: PathBuf| {
        if candidate.as_os_str().is_empty() {
            return;
        }
        if seen.insert(candidate.clone()) {
            dirs.push(candidate);
        }
    };

    if let Some(path) = base_path {
        for entry in std::env::split_paths(path) {
            push(entry);
        }
    }

    if let Some(home_dir) = home {
        push(home_dir.join(".volta").join("bin"));
        push(home_dir.join(".fnm").join("current").join("bin"));

        for fnm_root in [
            home_dir
                .join(".local")
                .join("share")
                .join("fnm")
                .join("node-versions"),
            home_dir
                .join("Library")
                .join("Application Support")
                .join("fnm")
                .join("node-versions"),
        ] {
            for bin_dir in sorted_versioned_bin_dirs(&fnm_root, &["installation", "bin"]) {
                push(bin_dir);
            }
        }

        let nvm_versions = home_dir.join(".nvm").join("versions").join("node");
        for bin_dir in sorted_versioned_bin_dirs(&nvm_versions, &["bin"]) {
            push(bin_dir);
        }

        push(home_dir.join(".asdf").join("shims"));
        push(home_dir.join(".mise").join("shims"));
    }

    push(PathBuf::from("/opt/homebrew/bin"));
    push(PathBuf::from("/usr/local/bin"));

    dirs
}

/// Locates `node_modules/typescript/lib/tsserver.js` in `project_root` or up to
/// [`MAX_MONOREPO_PARENT_LEVELS`] enclosing parent directories.
#[must_use]
pub fn discover_project_tsserver(project_root: &Path) -> Option<PathBuf> {
    for dir in project_root
        .ancestors()
        .take(MAX_MONOREPO_PARENT_LEVELS + 1)
    {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir
            .join("node_modules")
            .join("typescript")
            .join("lib")
            .join("tsserver.js");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Resolves `typescript-language-server`, the project's `tsserver.js`, and an augmented `PATH`
/// containing `node`.
///
/// Resolution priority:
/// 1. Project- or monorepo-local `node_modules/.bin/typescript-language-server` (up to 3 parents)
/// 2. Omakase cache `<cache_dir>/tools/ts-lsp/node_modules/.bin/typescript-language-server`
/// 3. `extra_bin_dirs` and [`discover_node_bin_dirs`]
#[must_use]
pub fn resolve_ts_language_server(
    project_root: &Path,
    paths: &KovaPaths,
    extra_bin_dirs: &[PathBuf],
) -> Option<TsLanguageServerResolution> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let base_path = std::env::var_os("PATH");
    resolve_ts_language_server_with_env(
        project_root,
        paths,
        extra_bin_dirs,
        home.as_deref(),
        base_path.as_deref(),
    )
}

/// Deterministic, environment-injectable variant of [`resolve_ts_language_server`] for tests.
#[must_use]
pub fn resolve_ts_language_server_with_env(
    project_root: &Path,
    paths: &KovaPaths,
    extra_bin_dirs: &[PathBuf],
    home: Option<&Path>,
    base_path: Option<&OsStr>,
) -> Option<TsLanguageServerResolution> {
    let search_dirs = combined_node_bin_dirs(extra_bin_dirs, home, base_path);
    let node_bin_dir = find_bin_dir_for_executable(&search_dirs, NODE_BIN);
    let augmented_path = build_node_augmented_path(node_bin_dir.as_deref(), &search_dirs);
    let tsserver_path = discover_project_tsserver(project_root);

    // Priority 1: local project or enclosing monorepo node_modules/.bin
    for dir in project_root
        .ancestors()
        .take(MAX_MONOREPO_PARENT_LEVELS + 1)
    {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let bin_dir = dir.join("node_modules").join(".bin");
        if let Some(program) = find_executable_in_dir(&bin_dir, TS_LANGUAGE_SERVER_BIN) {
            return Some(TsLanguageServerResolution {
                program,
                source: TsLanguageServerSource::ProjectLocal,
                tsserver_path,
                node_bin_dir,
                augmented_path,
            });
        }
    }

    // Priority 2: Kova Omakase cache (<cache_dir>/tools/ts-lsp/node_modules/.bin)
    let omakase_bin_dir = omakase_ts_lsp_dir(paths).join("node_modules").join(".bin");
    if let Some(program) = find_executable_in_dir(&omakase_bin_dir, TS_LANGUAGE_SERVER_BIN) {
        return Some(TsLanguageServerResolution {
            program,
            source: TsLanguageServerSource::OmakaseCache,
            tsserver_path,
            node_bin_dir,
            augmented_path,
        });
    }

    // Priority 3: extra_bin_dirs + discovered Node/system bin directories
    for dir in &search_dirs {
        if let Some(program) = find_executable_in_dir(dir, TS_LANGUAGE_SERVER_BIN) {
            return Some(TsLanguageServerResolution {
                program,
                source: TsLanguageServerSource::SystemPath,
                tsserver_path,
                node_bin_dir,
                augmented_path,
            });
        }
    }

    None
}

/// Ensures `typescript-language-server` is installed in Kova's Omakase cache
/// (`<cache_dir>/tools/ts-lsp`) using the discovered `npm` binary.
///
/// Serializes concurrent callers so only a single `npm install` runs at a time.
///
/// # Errors
/// Returns [`ToolchainError::ToolNotInstalled`] when `npm` cannot be located or the expected
/// executable is missing after installation, [`ToolchainError::Io`] when creating the cache
/// directory fails, or [`ToolchainError::ProcessFailed`] when `npm install` fails (for example,
/// when offline).
pub async fn ensure_omakase_ts_language_server(
    paths: &KovaPaths,
    extra_bin_dirs: &[PathBuf],
) -> Result<PathBuf, ToolchainError> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let base_path = std::env::var_os("PATH");
    ensure_omakase_ts_language_server_with_env(
        paths,
        extra_bin_dirs,
        home.as_deref(),
        base_path.as_deref(),
    )
    .await
}

/// Deterministic, environment-injectable variant of [`ensure_omakase_ts_language_server`] for tests.
///
/// # Errors
/// Same as [`ensure_omakase_ts_language_server`].
pub async fn ensure_omakase_ts_language_server_with_env(
    paths: &KovaPaths,
    extra_bin_dirs: &[PathBuf],
    home: Option<&Path>,
    base_path: Option<&OsStr>,
) -> Result<PathBuf, ToolchainError> {
    let search_dirs = combined_node_bin_dirs(extra_bin_dirs, home, base_path);
    ensure_omakase_ts_language_server_in_dirs(paths, &search_dirs).await
}

async fn ensure_omakase_ts_language_server_in_dirs(
    paths: &KovaPaths,
    search_dirs: &[PathBuf],
) -> Result<PathBuf, ToolchainError> {
    let lock = OMAKASE_TS_LSP_INSTALL_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().await;

    let install_dir = omakase_ts_lsp_dir(paths);
    let omakase_bin_dir = install_dir.join("node_modules").join(".bin");
    if let Some(existing) = find_executable_in_dir(&omakase_bin_dir, TS_LANGUAGE_SERVER_BIN) {
        return Ok(existing);
    }

    let npm_path = search_dirs
        .iter()
        .find_map(|dir| find_executable_in_dir(dir, NPM_BIN))
        .ok_or_else(|| ToolchainError::ToolNotInstalled {
            tool: NPM_BIN.to_owned(),
            expected_path: "PATH, Volta, fnm, nvm, asdf, mise, or Homebrew".to_owned(),
        })?;

    let node_bin_dir = find_bin_dir_for_executable(search_dirs, NODE_BIN);
    let augmented_path = build_node_augmented_path(node_bin_dir.as_deref(), search_dirs);

    fs::create_dir_all(&install_dir)
        .map_err(|err| ToolchainError::io(install_dir.display().to_string(), &err))?;

    let output = Command::new(&npm_path)
        .args([
            "install",
            "--prefix",
            &install_dir.to_string_lossy(),
            "--no-audit",
            "--no-fund",
            "typescript-language-server",
            "typescript",
        ])
        .env("PATH", &augmented_path)
        .output()
        .await
        .map_err(|err| ToolchainError::ProcessFailed {
            program: npm_path.display().to_string(),
            status: "failed to spawn".to_owned(),
            stderr: err.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(ToolchainError::ProcessFailed {
            program: npm_path.display().to_string(),
            status: output.status.to_string(),
            stderr: detail,
        });
    }

    find_executable_in_dir(&omakase_bin_dir, TS_LANGUAGE_SERVER_BIN).ok_or_else(|| {
        ToolchainError::ToolNotInstalled {
            tool: TS_LANGUAGE_SERVER_BIN.to_owned(),
            expected_path: omakase_bin_dir
                .join(TS_LANGUAGE_SERVER_BIN)
                .display()
                .to_string(),
        }
    })
}

/// Builds a deduplicated `PATH` containing discovered Node/npm binary directories (Volta, fnm,
/// nvm, asdf, mise, Homebrew, plus the current `PATH`) with the resolved `node` directory placed
/// first so `#!/usr/bin/env node` resolves when launched from `Kova.app` (`KOVA-129`).
#[must_use]
pub fn build_node_tool_path(extra_bin_dirs: &[PathBuf]) -> OsString {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let base_path = std::env::var_os("PATH");
    build_node_tool_path_with_env(extra_bin_dirs, home.as_deref(), base_path.as_deref())
}

/// Deterministic, environment-injectable variant of [`build_node_tool_path`] for tests (`KOVA-129`).
#[must_use]
pub fn build_node_tool_path_with_env(
    extra_bin_dirs: &[PathBuf],
    home: Option<&Path>,
    base_path: Option<&OsStr>,
) -> OsString {
    let search_dirs = combined_node_bin_dirs(extra_bin_dirs, home, base_path);
    let node_bin_dir = find_bin_dir_for_executable(&search_dirs, NODE_BIN);
    build_node_augmented_path(node_bin_dir.as_deref(), &search_dirs)
}

/// Locates `node_modules/.bin/<bin_name>` in `project_root` or up to
/// [`MAX_MONOREPO_PARENT_LEVELS`] enclosing parent directories, skipping any path inside
/// `node_modules` (`KOVA-129`).
#[must_use]
pub fn discover_local_node_bin(project_root: &Path, bin_name: &str) -> Option<PathBuf> {
    for dir in candidate_monorepo_dirs(project_root) {
        let bin_dir = dir.join("node_modules").join(".bin");
        if let Some(program) = find_executable_in_dir(&bin_dir, bin_name) {
            return Some(program);
        }
    }
    None
}

/// Discovers project- or monorepo-local Biome, Prettier, and `ESLint` installations (`KOVA-129`).
///
/// Each tool is reported only when both its configuration (file or `package.json` field) and its
/// local `node_modules/.bin/<tool>` executable exist within `project_root` or up to
/// [`MAX_MONOREPO_PARENT_LEVELS`] parent directories (skipping `node_modules` ancestors).
#[must_use]
pub fn discover_js_project_tools(project_root: &Path) -> JsProjectTools {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let base_path = std::env::var_os("PATH");
    discover_js_project_tools_with_env(project_root, &[], home.as_deref(), base_path.as_deref())
}

/// Deterministic, environment-injectable variant of [`discover_js_project_tools`] for tests
/// (`KOVA-129`).
#[must_use]
pub fn discover_js_project_tools_with_env(
    project_root: &Path,
    extra_bin_dirs: &[PathBuf],
    home: Option<&Path>,
    base_path: Option<&OsStr>,
) -> JsProjectTools {
    let augmented_path = build_node_tool_path_with_env(extra_bin_dirs, home, base_path);
    JsProjectTools {
        biome: discover_single_js_tool(project_root, NodeJsToolKind::Biome, &augmented_path),
        prettier: discover_single_js_tool(project_root, NodeJsToolKind::Prettier, &augmented_path),
        eslint: discover_single_js_tool(project_root, NodeJsToolKind::Eslint, &augmented_path),
    }
}

fn discover_single_js_tool(
    project_root: &Path,
    kind: NodeJsToolKind,
    augmented_path: &OsStr,
) -> Option<DiscoveredJsTool> {
    let config_path = discover_js_tool_config(project_root, kind)?;
    let binary = discover_local_node_bin(project_root, kind.binary_name())?;
    let config_dir = config_path
        .parent()
        .map_or_else(|| project_root.to_path_buf(), Path::to_path_buf);
    Some(DiscoveredJsTool {
        kind,
        binary,
        config_path,
        config_dir,
        augmented_path: augmented_path.to_os_string(),
    })
}

fn discover_js_tool_config(project_root: &Path, kind: NodeJsToolKind) -> Option<PathBuf> {
    let (config_files, package_json_key): (&[&str], Option<&str>) = match kind {
        NodeJsToolKind::Biome => (BIOME_CONFIG_FILES, None),
        NodeJsToolKind::Prettier => (PRETTIER_CONFIG_FILES, Some("prettier")),
        NodeJsToolKind::Eslint => (ESLINT_CONFIG_FILES, Some("eslintConfig")),
    };

    for dir in candidate_monorepo_dirs(project_root) {
        for name in config_files {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if let Some(key) = package_json_key {
            let package_json = dir.join("package.json");
            if package_json_has_key(&package_json, key) {
                return Some(package_json);
            }
        }
    }
    None
}

fn candidate_monorepo_dirs(project_root: &Path) -> Vec<&Path> {
    project_root
        .ancestors()
        .take(MAX_MONOREPO_PARENT_LEVELS + 1)
        .filter(|dir| {
            !dir.as_os_str().is_empty()
                && !dir
                    .components()
                    .any(|component| component.as_os_str() == "node_modules")
        })
        .collect()
}

fn package_json_has_key(package_json: &Path, key: &str) -> bool {
    let Ok(contents) = fs::read_to_string(package_json) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return false;
    };
    parsed
        .as_object()
        .is_some_and(|object| object.get(key).is_some_and(|value| !value.is_null()))
}

fn combined_node_bin_dirs(
    extra_bin_dirs: &[PathBuf],
    home: Option<&Path>,
    base_path: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    for dir in extra_bin_dirs
        .iter()
        .cloned()
        .chain(discover_node_bin_dirs_with_path(home, base_path))
    {
        if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
            dirs.push(dir);
        }
    }
    dirs
}

fn build_node_augmented_path(node_bin_dir: Option<&Path>, search_dirs: &[PathBuf]) -> OsString {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    if let Some(node_dir) = node_bin_dir
        && !node_dir.as_os_str().is_empty()
        && seen.insert(node_dir.to_path_buf())
    {
        entries.push(node_dir.to_path_buf());
    }

    for dir in search_dirs {
        if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
            entries.push(dir.clone());
        }
    }

    std::env::join_paths(&entries).unwrap_or_default()
}

fn find_bin_dir_for_executable(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter()
        .find(|dir| find_executable_in_dir(dir, name).is_some())
        .cloned()
}

fn sorted_versioned_bin_dirs(root: &Path, tail_components: &[&str]) -> Vec<PathBuf> {
    let Ok(read_dir) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut entries: Vec<((u64, u64, u64), String, PathBuf)> = Vec::new();
    for entry in read_dir.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(semver) = parse_node_semver(name_str) else {
            continue;
        };
        let mut candidate = entry.path();
        for component in tail_components {
            candidate.push(component);
        }
        if candidate.is_dir() {
            entries.push((semver, name_str.to_owned(), candidate));
        }
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    entries.into_iter().map(|(_, _, path)| path).collect()
}

fn parse_node_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    let core = trimmed
        .split(['-', '+'])
        .next()
        .filter(|part| !part.is_empty())?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().map_or(Ok(0), str::parse::<u64>).ok()?;
    let patch = parts.next().map_or(Ok(0), str::parse::<u64>).ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn find_executable_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        for ext in ["cmd", "exe", "bat"] {
            let candidate = dir.join(format!("{name}.{ext}"));
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    let candidate = dir.join(name);
    is_executable_file(&candidate).then_some(candidate)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "unit tests assert deterministic Node/TS LSP resolution"
)]
mod tests {
    use super::*;

    fn create_fake_executable(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(path, contents).expect("write fake executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))
                .expect("chmod fake executable");
        }
    }

    fn bin_name(name: &str) -> String {
        if cfg!(windows) {
            format!("{name}.cmd")
        } else {
            name.to_owned()
        }
    }

    fn test_kova_paths(root: &Path) -> KovaPaths {
        KovaPaths::from_roots(root.join("config"), root.join("data"), root.join("cache"))
            .expect("test KovaPaths")
    }

    #[test]
    fn discover_node_bin_dirs_orders_nvm_highest_semver_and_includes_volta_fnm_homebrew() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");

        let nvm_v18 = home.join(".nvm/versions/node/v18.20.4/bin");
        let nvm_v20 = home.join(".nvm/versions/node/v20.11.0/bin");
        let nvm_v22 = home.join(".nvm/versions/node/v22.5.1/bin");
        let nvm_v9 = home.join(".nvm/versions/node/v9.11.2/bin");
        for dir in [&nvm_v18, &nvm_v20, &nvm_v22, &nvm_v9] {
            fs::create_dir_all(dir).expect("create nvm bin dir");
        }

        let fnm_v20 = home.join(".local/share/fnm/node-versions/v20.9.0/installation/bin");
        let fnm_v22 = home.join(".local/share/fnm/node-versions/v22.2.0/installation/bin");
        for dir in [&fnm_v20, &fnm_v22] {
            fs::create_dir_all(dir).expect("create fnm bin dir");
        }

        let base_path = OsString::from("/usr/bin:/bin");
        let dirs = discover_node_bin_dirs_with_path(Some(&home), Some(&base_path));

        let pos = |target: &Path| {
            dirs.iter()
                .position(|dir| dir == target)
                .expect("expected dir in discovered list")
        };

        assert!(pos(&home.join(".volta/bin")) < pos(&home.join(".fnm/current/bin")));
        assert!(pos(&fnm_v22) < pos(&fnm_v20));
        assert!(pos(&nvm_v22) < pos(&nvm_v20));
        assert!(pos(&nvm_v20) < pos(&nvm_v18));
        assert!(pos(&nvm_v18) < pos(&nvm_v9));
        assert!(dirs.contains(&home.join(".asdf/shims")));
        assert!(dirs.contains(&home.join(".mise/shims")));
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(dirs.contains(&PathBuf::from("/usr/local/bin")));
    }

    #[test]
    fn resolve_ts_language_server_respects_local_over_omakase_over_system_priority() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = test_kova_paths(tmp.path());
        let project = tmp.path().join("project");
        fs::create_dir_all(&project).expect("project dir");

        let system_bin = tmp.path().join("system-bin");
        let system_ts_lsp = system_bin.join(bin_name(TS_LANGUAGE_SERVER_BIN));
        let node_bin = system_bin.join(bin_name(NODE_BIN));
        create_fake_executable(&system_ts_lsp, "#!/bin/sh\nexit 0\n");
        create_fake_executable(&node_bin, "#!/bin/sh\nexit 0\n");

        // 1) Only system/extra bin present -> SystemPath
        let resolved = resolve_ts_language_server_with_env(
            &project,
            &paths,
            std::slice::from_ref(&system_bin),
            Some(&tmp.path().join("empty-home")),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("system resolution");
        assert_eq!(resolved.program, system_ts_lsp);
        assert_eq!(resolved.source, TsLanguageServerSource::SystemPath);
        assert_eq!(resolved.node_bin_dir.as_deref(), Some(system_bin.as_path()));
        let path_entries: Vec<PathBuf> = std::env::split_paths(&resolved.augmented_path).collect();
        assert_eq!(path_entries.first(), Some(&system_bin));

        // 2) Add Omakase cache -> OmakaseCache beats SystemPath
        let omakase_ts_lsp = omakase_ts_lsp_dir(&paths)
            .join("node_modules/.bin")
            .join(bin_name(TS_LANGUAGE_SERVER_BIN));
        create_fake_executable(&omakase_ts_lsp, "#!/bin/sh\nexit 0\n");
        let resolved = resolve_ts_language_server_with_env(
            &project,
            &paths,
            std::slice::from_ref(&system_bin),
            Some(&tmp.path().join("empty-home")),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("omakase resolution");
        assert_eq!(resolved.program, omakase_ts_lsp);
        assert_eq!(resolved.source, TsLanguageServerSource::OmakaseCache);

        // 3) Add project-local node_modules/.bin -> ProjectLocal beats OmakaseCache
        let local_ts_lsp = project
            .join("node_modules/.bin")
            .join(bin_name(TS_LANGUAGE_SERVER_BIN));
        create_fake_executable(&local_ts_lsp, "#!/bin/sh\nexit 0\n");
        let resolved = resolve_ts_language_server_with_env(
            &project,
            &paths,
            std::slice::from_ref(&system_bin),
            Some(&tmp.path().join("empty-home")),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("local resolution");
        assert_eq!(resolved.program, local_ts_lsp);
        assert_eq!(resolved.source, TsLanguageServerSource::ProjectLocal);
    }

    #[test]
    fn discovers_project_and_monorepo_parent_tsserver_js() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let monorepo = tmp.path().join("monorepo");
        let app = monorepo.join("packages/web/app");
        fs::create_dir_all(&app).expect("app dir");

        let root_tsserver = monorepo.join("node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(root_tsserver.parent().expect("tsserver parent")).expect("mkdir");
        fs::write(&root_tsserver, "// fake tsserver").expect("write root tsserver");

        // 3 levels up -> found!
        assert_eq!(discover_project_tsserver(&app), Some(root_tsserver.clone()));

        // Local override in package beats parent monorepo tsserver
        let local_tsserver = app.join("node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(local_tsserver.parent().expect("local parent")).expect("mkdir");
        fs::write(&local_tsserver, "// local tsserver").expect("write local tsserver");
        assert_eq!(discover_project_tsserver(&app), Some(local_tsserver));

        // 4 levels up (beyond MAX_MONOREPO_PARENT_LEVELS = 3) -> not found
        let too_deep = monorepo.join("a/b/c/d");
        fs::create_dir_all(&too_deep).expect("too deep dir");
        assert_eq!(discover_project_tsserver(&too_deep), None);
    }

    #[test]
    fn resolves_monorepo_parent_ts_lsp_and_nvm_highest_node_in_augmented_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = test_kova_paths(tmp.path());
        let home = tmp.path().join("home");

        let nvm_v20_bin = home.join(".nvm/versions/node/v20.10.0/bin");
        let nvm_v22_bin = home.join(".nvm/versions/node/v22.9.0/bin");
        create_fake_executable(&nvm_v20_bin.join(bin_name(NODE_BIN)), "#!/bin/sh\nexit 0\n");
        create_fake_executable(&nvm_v22_bin.join(bin_name(NODE_BIN)), "#!/bin/sh\nexit 0\n");

        let monorepo = tmp.path().join("repo");
        let pkg = monorepo.join("apps/ccp-front");
        fs::create_dir_all(&pkg).expect("pkg dir");

        let monorepo_lsp = monorepo
            .join("node_modules/.bin")
            .join(bin_name(TS_LANGUAGE_SERVER_BIN));
        create_fake_executable(&monorepo_lsp, "#!/bin/sh\nexit 0\n");
        let monorepo_tsserver = monorepo.join("node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(monorepo_tsserver.parent().expect("parent")).expect("mkdir");
        fs::write(&monorepo_tsserver, "// tsserver").expect("write tsserver");

        let resolved = resolve_ts_language_server_with_env(
            &pkg,
            &paths,
            &[],
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("monorepo resolution");

        assert_eq!(resolved.program, monorepo_lsp);
        assert_eq!(resolved.source, TsLanguageServerSource::ProjectLocal);
        assert_eq!(resolved.tsserver_path, Some(monorepo_tsserver));
        assert_eq!(resolved.node_bin_dir, Some(nvm_v22_bin.clone()));
        let path_entries: Vec<PathBuf> = std::env::split_paths(&resolved.augmented_path).collect();
        assert_eq!(path_entries.first(), Some(&nvm_v22_bin));
    }

    #[tokio::test]
    async fn ensure_omakase_ts_lsp_returns_existing_cache_without_spawning_npm() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = test_kova_paths(tmp.path());
        let cached = omakase_ts_lsp_dir(&paths)
            .join("node_modules/.bin")
            .join(bin_name(TS_LANGUAGE_SERVER_BIN));
        create_fake_executable(&cached, "#!/bin/sh\nexit 0\n");

        let result = ensure_omakase_ts_language_server_with_env(
            &paths,
            &[],
            Some(&tmp.path().join("no-home")),
            Some(OsStr::new("")),
        )
        .await
        .expect("cached omakase binary should be returned directly");

        assert_eq!(result, cached);
    }

    #[tokio::test]
    async fn ensure_omakase_ts_lsp_errors_cleanly_when_npm_is_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = test_kova_paths(tmp.path());

        let result = ensure_omakase_ts_language_server_in_dirs(&paths, &[]).await;

        assert!(
            matches!(
                result,
                Err(ToolchainError::ToolNotInstalled { ref tool, .. }) if tool == NPM_BIN
            ),
            "expected ToolNotInstalled for npm, got: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_omakase_ts_lsp_invokes_npm_with_prefix_and_augmented_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = test_kova_paths(tmp.path());
        let fake_bin = tmp.path().join("fake-node-bin");
        let fake_node = fake_bin.join("node");
        let fake_npm = fake_bin.join("npm");
        let args_log = tmp.path().join("npm-args.log");
        let path_log = tmp.path().join("npm-path.log");
        create_fake_executable(&fake_node, "#!/bin/sh\nexit 0\n");

        let expected_prefix = omakase_ts_lsp_dir(&paths);
        let expected_bin = expected_prefix.join("node_modules/.bin/typescript-language-server");
        let script = format!(
            "#!/bin/sh\nset -e\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf '%s' \"$PATH\" > \"{}\"\nmkdir -p \"{}/node_modules/.bin\"\ncat <<'EOF' > \"{}\"\n#!/bin/sh\nexit 0\nEOF\nchmod +x \"{}\"\n",
            args_log.display(),
            path_log.display(),
            expected_prefix.display(),
            expected_bin.display(),
            expected_bin.display(),
        );
        create_fake_executable(&fake_npm, &script);

        let installed = ensure_omakase_ts_language_server_in_dirs(
            &paths,
            &[
                fake_bin.clone(),
                PathBuf::from("/bin"),
                PathBuf::from("/usr/bin"),
            ],
        )
        .await
        .expect("fake npm installs omakase ts-lsp");

        assert_eq!(installed, expected_bin);
        let recorded_args: Vec<String> = fs::read_to_string(&args_log)
            .expect("read npm args")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            recorded_args,
            vec![
                "install",
                "--prefix",
                &expected_prefix.display().to_string(),
                "--no-audit",
                "--no-fund",
                "typescript-language-server",
                "typescript",
            ]
        );
        let recorded_path = fs::read_to_string(&path_log).expect("read npm PATH");
        let path_parts: Vec<PathBuf> = std::env::split_paths(&recorded_path).collect();
        assert_eq!(path_parts.first(), Some(&fake_bin));
    }

    #[test]
    fn discovers_biome_prettier_and_eslint_configs_with_local_binaries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("web-app");
        let home = tmp.path().join("home");
        let nvm_bin = home.join(".nvm/versions/node/v22.4.0/bin");
        create_fake_executable(&nvm_bin.join(bin_name(NODE_BIN)), "#!/bin/sh\nexit 0\n");

        fs::create_dir_all(&project).expect("project dir");
        fs::write(project.join("biome.jsonc"), "{}").expect("biome.jsonc");
        fs::write(project.join(".prettierrc.json"), "{}").expect(".prettierrc.json");
        fs::write(project.join("eslint.config.mjs"), "export default [];")
            .expect("eslint.config.mjs");

        let biome_bin = project.join("node_modules/.bin").join(bin_name(BIOME_BIN));
        let prettier_bin = project
            .join("node_modules/.bin")
            .join(bin_name(PRETTIER_BIN));
        let eslint_bin = project.join("node_modules/.bin").join(bin_name(ESLINT_BIN));
        for bin in [&biome_bin, &prettier_bin, &eslint_bin] {
            create_fake_executable(bin, "#!/bin/sh\nexit 0\n");
        }

        let tools = discover_js_project_tools_with_env(
            &project,
            &[],
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
        );

        let biome = tools.biome.expect("biome discovered");
        assert_eq!(biome.kind, NodeJsToolKind::Biome);
        assert_eq!(biome.binary, biome_bin);
        assert_eq!(biome.config_path, project.join("biome.jsonc"));
        assert_eq!(biome.config_dir, project);
        let biome_path_entries: Vec<PathBuf> =
            std::env::split_paths(&biome.augmented_path).collect();
        assert_eq!(biome_path_entries.first(), Some(&nvm_bin));

        let prettier = tools.prettier.expect("prettier discovered");
        assert_eq!(prettier.kind, NodeJsToolKind::Prettier);
        assert_eq!(prettier.binary, prettier_bin);
        assert_eq!(prettier.config_path, project.join(".prettierrc.json"));

        let eslint = tools.eslint.expect("eslint discovered");
        assert_eq!(eslint.kind, NodeJsToolKind::Eslint);
        assert_eq!(eslint.binary, eslint_bin);
        assert_eq!(eslint.config_path, project.join("eslint.config.mjs"));
    }

    #[test]
    fn discovers_prettier_and_eslint_from_package_json_fields() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("pkg-json-app");
        fs::create_dir_all(&project).expect("project dir");
        fs::write(
            project.join("package.json"),
            r#"{"name":"demo","prettier":{"semi":false},"eslintConfig":{"extends":["eslint:recommended"]}}"#,
        )
        .expect("package.json");

        let prettier_bin = project
            .join("node_modules/.bin")
            .join(bin_name(PRETTIER_BIN));
        let eslint_bin = project.join("node_modules/.bin").join(bin_name(ESLINT_BIN));
        create_fake_executable(&prettier_bin, "#!/bin/sh\nexit 0\n");
        create_fake_executable(&eslint_bin, "#!/bin/sh\nexit 0\n");

        let tools = discover_js_project_tools_with_env(
            &project,
            &[],
            Some(&tmp.path().join("no-home")),
            Some(OsStr::new("/usr/bin:/bin")),
        );

        assert!(tools.biome.is_none());
        let prettier = tools.prettier.expect("prettier from package.json");
        assert_eq!(prettier.config_path, project.join("package.json"));
        let eslint = tools.eslint.expect("eslint from package.json");
        assert_eq!(eslint.config_path, project.join("package.json"));
    }

    #[test]
    fn discovers_js_tools_in_monorepo_up_to_three_parents_and_skips_node_modules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let monorepo = tmp.path().join("monorepo");
        let nested_3 = monorepo.join("packages/web/app");
        let nested_4 = monorepo.join("a/b/c/d");
        let inside_nm = monorepo.join("node_modules/some-pkg");
        for dir in [&nested_3, &nested_4, &inside_nm] {
            fs::create_dir_all(dir).expect("mkdir");
        }

        fs::write(monorepo.join("biome.json"), "{}").expect("biome.json");
        let biome_bin = monorepo.join("node_modules/.bin").join(bin_name(BIOME_BIN));
        create_fake_executable(&biome_bin, "#!/bin/sh\nexit 0\n");

        // 3 levels up -> discovered
        let tools_3 = discover_js_project_tools_with_env(&nested_3, &[], None, None);
        let biome = tools_3.biome.expect("biome found 3 levels up");
        assert_eq!(biome.binary, biome_bin);
        assert_eq!(biome.config_path, monorepo.join("biome.json"));
        assert_eq!(biome.config_dir, monorepo);

        // 4 levels up -> beyond MAX_MONOREPO_PARENT_LEVELS
        let tools_4 = discover_js_project_tools_with_env(&nested_4, &[], None, None);
        assert!(tools_4.biome.is_none());

        // Inside node_modules -> skipped
        fs::write(inside_nm.join("biome.json"), "{}").expect("nested biome.json");
        let nm_bin = inside_nm
            .join("node_modules/.bin")
            .join(bin_name(BIOME_BIN));
        create_fake_executable(&nm_bin, "#!/bin/sh\nexit 0\n");
        let tools_nm = discover_js_project_tools_with_env(&inside_nm, &[], None, None);
        // Should resolve monorepo root (2 levels up, outside node_modules), never inside node_modules
        let nm_resolved = tools_nm.biome.expect("falls back to non-node_modules root");
        assert_eq!(nm_resolved.config_dir, monorepo);
        assert_eq!(nm_resolved.binary, biome_bin);
    }

    #[test]
    fn requires_both_config_and_local_binary_for_js_tools() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_only = tmp.path().join("config-only");
        let bin_only = tmp.path().join("bin-only");
        fs::create_dir_all(&config_only).expect("mkdir");
        fs::create_dir_all(&bin_only).expect("mkdir");

        fs::write(config_only.join("biome.json"), "{}").expect("biome.json");
        fs::write(
            config_only.join("prettier.config.cjs"),
            "module.exports = {};",
        )
        .expect("prettier.config.cjs");
        fs::write(config_only.join(".eslintrc.json"), "{}").expect(".eslintrc.json");

        let tools = discover_js_project_tools_with_env(&config_only, &[], None, None);
        assert!(tools.biome.is_none());
        assert!(tools.prettier.is_none());
        assert!(tools.eslint.is_none());

        create_fake_executable(
            &bin_only.join("node_modules/.bin").join(bin_name(BIOME_BIN)),
            "#!/bin/sh\nexit 0\n",
        );
        create_fake_executable(
            &bin_only
                .join("node_modules/.bin")
                .join(bin_name(PRETTIER_BIN)),
            "#!/bin/sh\nexit 0\n",
        );
        create_fake_executable(
            &bin_only
                .join("node_modules/.bin")
                .join(bin_name(ESLINT_BIN)),
            "#!/bin/sh\nexit 0\n",
        );

        let tools_bin = discover_js_project_tools_with_env(&bin_only, &[], None, None);
        assert!(tools_bin.biome.is_none());
        assert!(tools_bin.prettier.is_none());
        assert!(tools_bin.eslint.is_none());
    }

    #[test]
    fn resolve_js_debug_respects_env_omakase_local_and_vscode_priority() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = test_kova_paths(tmp.path());
        let project = tmp.path().join("project");
        let home = tmp.path().join("home");
        fs::create_dir_all(&project).expect("project dir");
        fs::create_dir_all(&home).expect("home dir");

        let node_dir = tmp.path().join("node-bin");
        let node_bin = node_dir.join(bin_name(NODE_BIN));
        create_fake_executable(&node_bin, "#!/bin/sh\nexit 0\n");

        // Nothing installed yet -> None
        assert!(
            resolve_js_debug_with_env(
                Some(&project),
                &paths,
                std::slice::from_ref(&node_dir),
                None,
                Some(&home),
                Some(OsStr::new("/usr/bin:/bin")),
            )
            .is_none()
        );

        // 4. VS Code extension (highest semver wins, companion ignored)
        let vscode_old =
            home.join(".vscode/extensions/ms-vscode.js-debug-1.90.0/src/dapDebugServer.js");
        let vscode_new =
            home.join(".vscode/extensions/ms-vscode.js-debug-1.97.2/src/dapDebugServer.js");
        let vscode_companion = home
            .join(".vscode/extensions/ms-vscode.js-debug-companion-1.1.3/src/dapDebugServer.js");
        for file in [&vscode_old, &vscode_new, &vscode_companion] {
            fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
            fs::write(file, "// js-debug").expect("write");
        }
        let resolved_vscode = resolve_js_debug_with_env(
            Some(&project),
            &paths,
            std::slice::from_ref(&node_dir),
            None,
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("should resolve from VS Code extensions");
        assert_eq!(resolved_vscode.source, JsDebugSource::VsCodeExtension);
        assert_eq!(resolved_vscode.server_script, vscode_new);
        assert_eq!(resolved_vscode.node_program, Some(node_bin.clone()));
        assert_eq!(resolved_vscode.node_bin_dir, Some(node_dir.clone()));

        // 3. Project-local node_modules overrides VS Code extension
        let local_script = project.join("node_modules/@vscode/js-debug/src/dapDebugServer.js");
        fs::create_dir_all(local_script.parent().expect("parent")).expect("mkdir");
        fs::write(&local_script, "// local js-debug").expect("write");
        let resolved_local = resolve_js_debug_with_env(
            Some(&project),
            &paths,
            std::slice::from_ref(&node_dir),
            None,
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("should resolve from project-local node_modules");
        assert_eq!(resolved_local.source, JsDebugSource::ProjectLocal);
        assert_eq!(resolved_local.server_script, local_script);

        // 2. Omakase cache overrides project-local and VS Code
        let omakase_script = omakase_js_debug_dir(&paths).join("src/dapDebugServer.js");
        fs::create_dir_all(omakase_script.parent().expect("parent")).expect("mkdir");
        fs::write(&omakase_script, "// omakase js-debug").expect("write");
        let resolved_omakase = resolve_js_debug_with_env(
            Some(&project),
            &paths,
            std::slice::from_ref(&node_dir),
            None,
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("should resolve from Omakase cache");
        assert_eq!(resolved_omakase.source, JsDebugSource::OmakaseCache);
        assert_eq!(resolved_omakase.server_script, omakase_script);

        // 1. KOVA_JS_DEBUG_PATH env override takes highest priority (file or directory)
        let env_dir = tmp.path().join("custom-js-debug");
        let env_script = env_dir.join("src/dapDebugServer.js");
        fs::create_dir_all(env_script.parent().expect("parent")).expect("mkdir");
        fs::write(&env_script, "// env js-debug").expect("write");

        let resolved_env_file = resolve_js_debug_with_env(
            Some(&project),
            &paths,
            std::slice::from_ref(&node_dir),
            Some(&env_script),
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("should resolve from KOVA_JS_DEBUG_PATH file");
        assert_eq!(resolved_env_file.source, JsDebugSource::EnvVar);
        assert_eq!(resolved_env_file.server_script, env_script);

        let resolved_env_dir = resolve_js_debug_with_env(
            Some(&project),
            &paths,
            std::slice::from_ref(&node_dir),
            Some(&env_dir),
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("should resolve from KOVA_JS_DEBUG_PATH directory");
        assert_eq!(resolved_env_dir.source, JsDebugSource::EnvVar);
        assert_eq!(resolved_env_dir.server_script, env_script);
    }
}
