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

const TS_LANGUAGE_SERVER_BIN: &str = "typescript-language-server";
const NODE_BIN: &str = "node";
const NPM_BIN: &str = "npm";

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
}
