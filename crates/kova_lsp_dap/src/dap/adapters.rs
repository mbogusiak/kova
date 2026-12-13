//! Multi-runtime Debug Adapter Protocol support (`KOVA-104`): JVM (`java-debug`),
//! Node.js (`js-debug`), and Dart / Flutter (`dart debug_adapter`), plus clear actionable
//! unavailable diagnostics when an adapter endpoint is not configured.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kova_config::worktree_port;
use kova_core::NodePackageManager;
use kova_toolchain::JS_DEBUG_PATH_ENV;
use serde_json::{Value, json};

use crate::dap::session::DebugTarget;

/// Environment variable naming a running `java-debug` DAP server (`host:port`).
pub const JVM_DAP_ADAPTER_ENV: &str = "KOVA_DAP_ADAPTER";
/// Environment variable naming a running Node.js (`js-debug`) DAP server (`host:port`).
pub const NODE_DAP_ADAPTER_ENV: &str = "KOVA_NODE_DAP_ADAPTER";
/// Environment variable naming a running Dart / Flutter DAP server (`host:port`).
pub const DART_DAP_ADAPTER_ENV: &str = "KOVA_DART_DAP_ADAPTER";

/// Runtime debug adapter family supported by Kova (`KOVA-104`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DebugAdapterKind {
    /// JVM (`java-debug` via `jdt.ls` / JDWP).
    #[default]
    Jvm,
    /// Node.js / TypeScript (`js-debug` / `pwa-node`).
    Node,
    /// Dart / Flutter (`dart debug_adapter` / `flutter debug_adapter`).
    Dart,
}

impl DebugAdapterKind {
    /// Human-readable adapter name.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Jvm => "java-debug (JVM)",
            Self::Node => "js-debug (Node.js)",
            Self::Dart => "dart debug_adapter (Dart/Flutter)",
        }
    }

    /// Environment variable configuring a TCP DAP endpoint (`host:port`) for this adapter.
    #[must_use]
    pub const fn endpoint_env_var(self) -> &'static str {
        match self {
            Self::Jvm => JVM_DAP_ADAPTER_ENV,
            Self::Node => NODE_DAP_ADAPTER_ENV,
            Self::Dart => DART_DAP_ADAPTER_ENV,
        }
    }

    /// Actionable error message shown when no adapter endpoint is available.
    #[must_use]
    pub fn unavailable_message(self) -> String {
        match self {
            Self::Jvm => format!(
                "java-debug adapter not reachable: start it through jdt.ls \
                 (`vscode.java.startDebugSession`) and set {JVM_DAP_ADAPTER_ENV}=host:port"
            ),
            Self::Node => format!(
                "js-debug adapter not available: install `vscode-js-debug` into Kova's Omakase \
                 cache (<cache_dir>/tools/js-debug/src/dapDebugServer.js), set \
                 {JS_DEBUG_PATH_ENV}=/path/to/dapDebugServer.js, or start a Node DAP server and \
                 set {NODE_DAP_ADAPTER_ENV}=host:port"
            ),
            Self::Dart => format!(
                "Dart/Flutter debug adapter not available: install the Dart/Flutter SDK \
                 (`dart debug_adapter`) and set {DART_DAP_ADAPTER_ENV}=host:port"
            ),
        }
    }

    /// Detects the best debug adapter for a target file or project root.
    ///
    /// File extension takes precedence over project-root manifest detection so polyglot
    /// workspaces select the adapter matching the active target.
    #[must_use]
    pub fn detect(project_root: Option<&Path>, target_file: Option<&Path>) -> Option<Self> {
        if let Some(ext) = target_file
            .and_then(Path::extension)
            .and_then(|e| e.to_str())
        {
            match ext.to_ascii_lowercase().as_str() {
                "java" | "kt" | "kts" | "groovy" | "scala" => return Some(Self::Jvm),
                "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" => {
                    return Some(Self::Node);
                }
                "dart" => return Some(Self::Dart),
                _ => {}
            }
        }
        let root = project_root?;
        if root.join("pubspec.yaml").is_file() {
            return Some(Self::Dart);
        }
        if root.join("package.json").is_file() {
            return Some(Self::Node);
        }
        if root.join("build.gradle").is_file()
            || root.join("build.gradle.kts").is_file()
            || root.join("settings.gradle").is_file()
            || root.join("settings.gradle.kts").is_file()
            || root.join("pom.xml").is_file()
        {
            return Some(Self::Jvm);
        }
        None
    }
}

/// Default `resolveSourceMapLocations` passed to `js-debug` so TypeScript / JSX / Vite / Jest
/// source maps resolve within the workspace while ignoring `node_modules` (`KOVA-131`).
#[must_use]
pub fn default_resolve_source_map_locations() -> Vec<String> {
    vec![
        "${workspaceFolder}/**".to_owned(),
        "!**/node_modules/**".to_owned(),
    ]
}

/// `launch` configuration for a Node.js / TypeScript script under `js-debug` (`pwa-node`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeLaunchConfig {
    /// Display name for the debug session.
    pub name: String,
    /// Script path or npm script entry point.
    pub program: Option<PathBuf>,
    /// Optional runtime executable (e.g. `npm`, `pnpm`, `yarn`, `node`).
    pub runtime_executable: Option<String>,
    /// Arguments passed to the runtime executable (e.g. `["run", "dev"]`).
    pub runtime_args: Vec<String>,
    /// Program arguments.
    pub args: Vec<String>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
    /// Suspend on the first line.
    pub stop_on_entry: bool,
    /// Enable source map resolution for TypeScript / JSX / bundled outputs (`KOVA-131`).
    pub source_maps: bool,
    /// Glob patterns controlling where `js-debug` resolves source maps (`KOVA-131`).
    pub resolve_source_map_locations: Vec<String>,
}

impl Default for NodeLaunchConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            program: None,
            runtime_executable: None,
            runtime_args: Vec::new(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            stop_on_entry: false,
            source_maps: true,
            resolve_source_map_locations: default_resolve_source_map_locations(),
        }
    }
}

impl NodeLaunchConfig {
    /// `launch` arguments understood by `js-debug` (`pwa-node`).
    #[must_use]
    pub fn arguments(&self) -> Value {
        let name = if self.name.is_empty() {
            "Debug Node.js".to_owned()
        } else {
            self.name.clone()
        };
        let mut args = json!({
            "type": "pwa-node",
            "request": "launch",
            "name": name,
            "args": self.args,
            "env": self.env,
            "console": "internalConsole",
            "stopOnEntry": self.stop_on_entry,
            "sourceMaps": self.source_maps,
            "skipFiles": ["<node_internals>/**"],
        });
        if !self.resolve_source_map_locations.is_empty() {
            args["resolveSourceMapLocations"] = json!(self.resolve_source_map_locations);
        }
        if let Some(program) = &self.program {
            args["program"] = json!(program.display().to_string());
        }
        if let Some(runtime) = &self.runtime_executable {
            args["runtimeExecutable"] = json!(runtime);
        }
        if !self.runtime_args.is_empty() {
            args["runtimeArgs"] = json!(self.runtime_args);
        }
        if let Some(cwd) = &self.cwd {
            args["cwd"] = json!(cwd.display().to_string());
        }
        args
    }

    /// As a [`DebugTarget::Launch`].
    #[must_use]
    pub fn target(&self) -> DebugTarget {
        DebugTarget::Launch(self.arguments())
    }
}

/// `attach` configuration for a Node.js inspector port (`--inspect`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeAttachConfig {
    /// Inspector host.
    pub address: String,
    /// Inspector port (default `9229`).
    pub port: u16,
    /// Optional local workspace root for source mapping.
    pub local_root: Option<PathBuf>,
}

impl NodeAttachConfig {
    /// Attaches to a local Node.js inspector listening on `port`.
    #[must_use]
    pub fn localhost(port: u16) -> Self {
        Self {
            address: "127.0.0.1".to_owned(),
            port,
            local_root: None,
        }
    }

    /// `attach` arguments understood by `js-debug` (`pwa-node`).
    #[must_use]
    pub fn arguments(&self) -> Value {
        let mut args = json!({
            "type": "pwa-node",
            "request": "attach",
            "name": format!("Attach Node.js ({}:{})", self.address, self.port),
            "address": self.address,
            "port": self.port,
            "sourceMaps": true,
            "resolveSourceMapLocations": default_resolve_source_map_locations(),
            "skipFiles": ["<node_internals>/**"],
        });
        if let Some(local_root) = &self.local_root {
            args["localRoot"] = json!(local_root.display().to_string());
        }
        args
    }

    /// As a [`DebugTarget::Attach`].
    #[must_use]
    pub fn target(&self) -> DebugTarget {
        DebugTarget::Attach(self.arguments())
    }
}

/// `launch` configuration for debugging Vitest tests under `js-debug` (`KOVA-131`).
///
/// Launches `<pm> exec [--] vitest run --pool=forks --poolOptions.forks.singleFork
/// --no-file-parallelism [<file>] [-t <test>]` in `cwd` with source maps enabled so breakpoints
/// in `.ts`/`.tsx` files hit reliably in a single worker process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VitestDebugConfig {
    /// Display name for the debug session.
    pub name: String,
    /// Working directory (worktree or package root).
    pub cwd: PathBuf,
    /// Package manager used to invoke `vitest`.
    pub package_manager: NodePackageManager,
    /// Optional test file to scope the run.
    pub test_file: Option<PathBuf>,
    /// Optional `-t` test name filter.
    pub test_name: Option<String>,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
    /// Suspend on the first line.
    pub stop_on_entry: bool,
}

impl VitestDebugConfig {
    /// Converts this Vitest configuration into a [`NodeLaunchConfig`] for `js-debug`.
    #[must_use]
    pub fn to_node_launch(&self) -> NodeLaunchConfig {
        let mut runtime_args = vec!["exec".to_owned()];
        if self.package_manager == NodePackageManager::Npm {
            runtime_args.push("--".to_owned());
        }
        runtime_args.extend([
            "vitest".to_owned(),
            "run".to_owned(),
            "--pool=forks".to_owned(),
            "--poolOptions.forks.singleFork".to_owned(),
            "--no-file-parallelism".to_owned(),
        ]);
        append_js_test_target_args(
            &mut runtime_args,
            &self.cwd,
            self.test_file.as_deref(),
            self.test_name.as_deref(),
        );
        NodeLaunchConfig {
            name: if self.name.is_empty() {
                "Debug Vitest".to_owned()
            } else {
                self.name.clone()
            },
            program: None,
            runtime_executable: Some(self.package_manager.command_name().to_owned()),
            runtime_args,
            args: Vec::new(),
            cwd: Some(self.cwd.clone()),
            env: self.env.clone(),
            stop_on_entry: self.stop_on_entry,
            source_maps: true,
            resolve_source_map_locations: default_resolve_source_map_locations(),
        }
    }

    /// `launch` arguments understood by `js-debug` (`pwa-node`).
    #[must_use]
    pub fn arguments(&self) -> Value {
        self.to_node_launch().arguments()
    }

    /// As a [`DebugTarget::Launch`].
    #[must_use]
    pub fn target(&self) -> DebugTarget {
        DebugTarget::Launch(self.arguments())
    }
}

/// `launch` configuration for debugging Jest tests under `js-debug` (`KOVA-131`).
///
/// Launches `<pm> exec [--] jest --runInBand [<file>] [-t <test>]` in `cwd` with source maps
/// enabled so breakpoints hit reliably in-process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JestDebugConfig {
    /// Display name for the debug session.
    pub name: String,
    /// Working directory (worktree or package root).
    pub cwd: PathBuf,
    /// Package manager used to invoke `jest`.
    pub package_manager: NodePackageManager,
    /// Optional test file to scope the run.
    pub test_file: Option<PathBuf>,
    /// Optional `-t` test name filter.
    pub test_name: Option<String>,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
    /// Suspend on the first line.
    pub stop_on_entry: bool,
}

impl JestDebugConfig {
    /// Converts this Jest configuration into a [`NodeLaunchConfig`] for `js-debug`.
    #[must_use]
    pub fn to_node_launch(&self) -> NodeLaunchConfig {
        let mut runtime_args = vec!["exec".to_owned()];
        if self.package_manager == NodePackageManager::Npm {
            runtime_args.push("--".to_owned());
        }
        runtime_args.extend(["jest".to_owned(), "--runInBand".to_owned()]);
        append_js_test_target_args(
            &mut runtime_args,
            &self.cwd,
            self.test_file.as_deref(),
            self.test_name.as_deref(),
        );
        NodeLaunchConfig {
            name: if self.name.is_empty() {
                "Debug Jest".to_owned()
            } else {
                self.name.clone()
            },
            program: None,
            runtime_executable: Some(self.package_manager.command_name().to_owned()),
            runtime_args,
            args: Vec::new(),
            cwd: Some(self.cwd.clone()),
            env: self.env.clone(),
            stop_on_entry: self.stop_on_entry,
            source_maps: true,
            resolve_source_map_locations: default_resolve_source_map_locations(),
        }
    }

    /// `launch` arguments understood by `js-debug` (`pwa-node`).
    #[must_use]
    pub fn arguments(&self) -> Value {
        self.to_node_launch().arguments()
    }

    /// As a [`DebugTarget::Launch`].
    #[must_use]
    pub fn target(&self) -> DebugTarget {
        DebugTarget::Launch(self.arguments())
    }
}

fn append_js_test_target_args(
    args: &mut Vec<String>,
    cwd: &Path,
    test_file: Option<&Path>,
    test_name: Option<&str>,
) {
    if let Some(file) = test_file {
        let rel = file.strip_prefix(cwd).unwrap_or(file);
        let rel_str = rel.to_string_lossy();
        if !rel_str.is_empty() {
            args.push(rel_str.into_owned());
        }
    }
    if let Some(name) = test_name.map(str::trim).filter(|name| !name.is_empty()) {
        args.push("-t".to_owned());
        args.push(name.to_owned());
    }
}

/// Whether browser React debugging launches Chrome/Edge or attaches to an existing remote
/// debugging port (`KOVA-131`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowserDebugMode {
    /// Launch a new browser instance pointed at `url`.
    #[default]
    Launch,
    /// Attach to an already-running browser with `--remote-debugging-port=<port>`.
    Attach {
        /// Chrome/Edge `DevTools` Protocol port (typically `9222`).
        port: u16,
    },
}

/// `pwa-chrome` DAP configuration for debugging React / Vite / Next.js apps in Chrome or Edge
/// (`KOVA-131`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserDebugConfig {
    /// Display name for the debug session.
    pub name: String,
    /// Target app URL (for example `http://localhost:5173` or worktree-offset port).
    pub url: String,
    /// Local workspace / worktree root mapped to served URLs (`webRoot`).
    pub web_root: PathBuf,
    /// Launch vs attach mode.
    pub mode: BrowserDebugMode,
    /// Optional browser executable override (for example Edge or Chrome Canary).
    pub runtime_executable: Option<String>,
    /// Enable source map resolution for JSX/TSX modules.
    pub source_maps: bool,
    /// Glob patterns controlling where `js-debug` resolves source maps.
    pub resolve_source_map_locations: Vec<String>,
    /// Glob patterns skipped while stepping.
    pub skip_files: Vec<String>,
}

impl BrowserDebugConfig {
    /// Creates a `pwa-chrome` launch configuration targeting `http://localhost:<port>` with
    /// `webRoot = web_root` and source maps enabled.
    #[must_use]
    pub fn react_localhost(port: u16, web_root: impl Into<PathBuf>) -> Self {
        Self {
            name: format!("Debug React (localhost:{port})"),
            url: format!("http://localhost:{port}"),
            web_root: web_root.into(),
            mode: BrowserDebugMode::Launch,
            runtime_executable: None,
            source_maps: true,
            resolve_source_map_locations: default_resolve_source_map_locations(),
            skip_files: vec!["<node_internals>/**".to_owned()],
        }
    }

    /// Creates a `pwa-chrome` launch configuration whose port incorporates the deterministic
    /// worktree offset from `KOVA-128` when `worktree_id` is `Some`.
    #[must_use]
    pub fn react_worktree(
        base_port: u16,
        worktree_id: Option<&str>,
        web_root: impl Into<PathBuf>,
    ) -> Self {
        let port = worktree_id
            .and_then(|id| worktree_port(base_port, id))
            .unwrap_or(base_port);
        Self::react_localhost(port, web_root)
    }

    /// Switches this browser configuration to attach to an existing browser debugging `port`.
    #[must_use]
    pub const fn with_attach_port(mut self, port: u16) -> Self {
        self.mode = BrowserDebugMode::Attach { port };
        self
    }

    /// `launch` / `attach` arguments understood by `js-debug` (`pwa-chrome`).
    #[must_use]
    pub fn arguments(&self) -> Value {
        let request = match self.mode {
            BrowserDebugMode::Launch => "launch",
            BrowserDebugMode::Attach { .. } => "attach",
        };
        let name = if self.name.is_empty() {
            "Debug React Browser".to_owned()
        } else {
            self.name.clone()
        };
        let mut args = json!({
            "type": "pwa-chrome",
            "request": request,
            "name": name,
            "url": self.url,
            "webRoot": self.web_root.display().to_string(),
            "sourceMaps": self.source_maps,
            "skipFiles": self.skip_files,
        });
        if !self.resolve_source_map_locations.is_empty() {
            args["resolveSourceMapLocations"] = json!(self.resolve_source_map_locations);
        }
        match self.mode {
            BrowserDebugMode::Launch => {
                if let Some(runtime) = &self.runtime_executable {
                    args["runtimeExecutable"] = json!(runtime);
                }
            }
            BrowserDebugMode::Attach { port } => {
                args["port"] = json!(port);
            }
        }
        args
    }

    /// As a [`DebugTarget::Launch`] or [`DebugTarget::Attach`].
    #[must_use]
    pub fn target(&self) -> DebugTarget {
        match self.mode {
            BrowserDebugMode::Launch => DebugTarget::Launch(self.arguments()),
            BrowserDebugMode::Attach { .. } => DebugTarget::Attach(self.arguments()),
        }
    }
}

/// `launch` configuration for a Dart or Flutter program/test under `dart debug_adapter`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DartLaunchConfig {
    /// Display name for the debug session.
    pub name: String,
    /// Entry-point Dart file (for example `lib/main.dart`, `bin/app.dart`, `test/app_test.dart`).
    pub program: PathBuf,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Program arguments.
    pub args: Vec<String>,
    /// Extra Dart/Flutter tool arguments.
    pub tool_args: Vec<String>,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
    /// Whether this target is a `dart test` / `flutter test` run.
    pub is_test: bool,
}

impl DartLaunchConfig {
    /// `launch` arguments understood by `dart debug_adapter` / `flutter debug_adapter`.
    #[must_use]
    pub fn arguments(&self) -> Value {
        let name = if self.name.is_empty() {
            "Debug Dart".to_owned()
        } else {
            self.name.clone()
        };
        let mut args = json!({
            "type": "dart",
            "request": "launch",
            "name": name,
            "program": self.program.display().to_string(),
            "args": self.args,
            "toolArgs": self.tool_args,
            "env": self.env,
            "console": "internalConsole",
            "noDebug": false,
        });
        if let Some(cwd) = &self.cwd {
            args["cwd"] = json!(cwd.display().to_string());
        }
        if self.is_test {
            args["test"] = json!(true);
        }
        args
    }

    /// As a [`DebugTarget::Launch`].
    #[must_use]
    pub fn target(&self) -> DebugTarget {
        DebugTarget::Launch(self.arguments())
    }
}

/// `attach` configuration for a running Dart VM Service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DartAttachConfig {
    /// Dart VM Service URI (for example `ws://127.0.0.1:8181/ws`).
    pub vm_service_uri: String,
    /// Working directory for source resolution.
    pub cwd: Option<PathBuf>,
}

impl DartAttachConfig {
    /// `attach` arguments understood by `dart debug_adapter`.
    #[must_use]
    pub fn arguments(&self) -> Value {
        let mut args = json!({
            "type": "dart",
            "request": "attach",
            "name": format!("Attach Dart ({})", self.vm_service_uri),
            "vmServiceUri": self.vm_service_uri,
        });
        if let Some(cwd) = &self.cwd {
            args["cwd"] = json!(cwd.display().to_string());
        }
        args
    }

    /// As a [`DebugTarget::Attach`].
    #[must_use]
    pub fn target(&self) -> DebugTarget {
        DebugTarget::Attach(self.arguments())
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "unit tests assert adapter detection and DAP argument serialization"
)]
mod tests {
    use super::*;

    #[test]
    fn detects_jvm_node_and_dart_adapters_from_file_and_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(DebugAdapterKind::detect(Some(tmp.path()), None), None);

        std::fs::write(tmp.path().join("package.json"), "{}").unwrap();
        assert_eq!(
            DebugAdapterKind::detect(Some(tmp.path()), None),
            Some(DebugAdapterKind::Node)
        );
        // File extension overrides project root in polyglot repos.
        assert_eq!(
            DebugAdapterKind::detect(Some(tmp.path()), Some(Path::new("lib/main.dart"))),
            Some(DebugAdapterKind::Dart)
        );
        assert_eq!(
            DebugAdapterKind::detect(Some(tmp.path()), Some(Path::new("src/App.java"))),
            Some(DebugAdapterKind::Jvm)
        );

        let dart_dir = tempfile::tempdir().unwrap();
        std::fs::write(dart_dir.path().join("pubspec.yaml"), "name: demo\n").unwrap();
        assert_eq!(
            DebugAdapterKind::detect(Some(dart_dir.path()), None),
            Some(DebugAdapterKind::Dart)
        );

        let jvm_dir = tempfile::tempdir().unwrap();
        std::fs::write(jvm_dir.path().join("pom.xml"), "<project/>").unwrap();
        assert_eq!(
            DebugAdapterKind::detect(Some(jvm_dir.path()), None),
            Some(DebugAdapterKind::Jvm)
        );
    }

    #[test]
    fn builds_node_and_dart_dap_launch_and_attach_arguments() {
        let node = NodeLaunchConfig {
            name: "Dev Server".to_owned(),
            program: Some(PathBuf::from("/work/src/index.ts")),
            runtime_executable: Some("npm".to_owned()),
            runtime_args: vec!["run".to_owned(), "dev".to_owned()],
            args: vec!["--port".to_owned(), "3000".to_owned()],
            cwd: Some(PathBuf::from("/work")),
            env: BTreeMap::from([("NODE_ENV".to_owned(), "development".to_owned())]),
            stop_on_entry: false,
            ..NodeLaunchConfig::default()
        };
        let node_args = node.arguments();
        assert_eq!(node_args["type"], "pwa-node");
        assert_eq!(node_args["request"], "launch");
        assert_eq!(node_args["runtimeExecutable"], "npm");
        assert_eq!(node_args["cwd"], "/work");
        assert_eq!(node_args["sourceMaps"], true);
        assert_eq!(
            node_args["resolveSourceMapLocations"],
            json!(["${workspaceFolder}/**", "!**/node_modules/**"])
        );
        assert_eq!(node_args["skipFiles"], json!(["<node_internals>/**"]));

        let node_attach = NodeAttachConfig::localhost(9229).arguments();
        assert_eq!(node_attach["request"], "attach");
        assert_eq!(node_attach["port"], 9229);

        let dart = DartLaunchConfig {
            name: "Counter Test".to_owned(),
            program: PathBuf::from("/app/test/counter_test.dart"),
            cwd: Some(PathBuf::from("/app")),
            is_test: true,
            ..DartLaunchConfig::default()
        };
        let dart_args = dart.arguments();
        assert_eq!(dart_args["type"], "dart");
        assert_eq!(dart_args["request"], "launch");
        assert_eq!(dart_args["test"], true);
        assert_eq!(dart_args["program"], "/app/test/counter_test.dart");

        let dart_attach = DartAttachConfig {
            vm_service_uri: "ws://127.0.0.1:8181/ws".to_owned(),
            cwd: Some(PathBuf::from("/app")),
        }
        .arguments();
        assert_eq!(dart_attach["request"], "attach");
        assert_eq!(dart_attach["vmServiceUri"], "ws://127.0.0.1:8181/ws");
    }

    #[test]
    fn unavailable_messages_name_expected_env_vars() {
        assert!(
            DebugAdapterKind::Jvm
                .unavailable_message()
                .contains(JVM_DAP_ADAPTER_ENV)
        );
        assert!(
            DebugAdapterKind::Node
                .unavailable_message()
                .contains(NODE_DAP_ADAPTER_ENV)
        );
        assert!(
            DebugAdapterKind::Node
                .unavailable_message()
                .contains(JS_DEBUG_PATH_ENV)
        );
        assert!(
            DebugAdapterKind::Dart
                .unavailable_message()
                .contains(DART_DAP_ADAPTER_ENV)
        );
    }

    #[test]
    fn builds_vitest_jest_and_react_browser_dap_payloads_with_source_maps_and_worktree_port() {
        let vitest = VitestDebugConfig {
            name: "Button renders".to_owned(),
            cwd: PathBuf::from("/worktrees/feat-ui"),
            package_manager: NodePackageManager::Pnpm,
            test_file: Some(PathBuf::from("/worktrees/feat-ui/src/Button.test.tsx")),
            test_name: Some("Button renders label".to_owned()),
            env: BTreeMap::new(),
            stop_on_entry: false,
        };
        let vitest_args = vitest.arguments();
        assert_eq!(vitest_args["type"], "pwa-node");
        assert_eq!(vitest_args["request"], "launch");
        assert_eq!(vitest_args["runtimeExecutable"], "pnpm");
        assert_eq!(vitest_args["cwd"], "/worktrees/feat-ui");
        assert_eq!(vitest_args["sourceMaps"], true);
        assert_eq!(
            vitest_args["resolveSourceMapLocations"],
            json!(["${workspaceFolder}/**", "!**/node_modules/**"])
        );
        assert_eq!(vitest_args["skipFiles"], json!(["<node_internals>/**"]));
        assert_eq!(
            vitest_args["runtimeArgs"],
            json!([
                "exec",
                "vitest",
                "run",
                "--pool=forks",
                "--poolOptions.forks.singleFork",
                "--no-file-parallelism",
                "src/Button.test.tsx",
                "-t",
                "Button renders label"
            ])
        );

        let jest = JestDebugConfig {
            name: "App mounts".to_owned(),
            cwd: PathBuf::from("/worktrees/feat-ui"),
            package_manager: NodePackageManager::Npm,
            test_file: Some(PathBuf::from("/worktrees/feat-ui/src/App.test.tsx")),
            test_name: Some("App mounts".to_owned()),
            env: BTreeMap::new(),
            stop_on_entry: false,
        };
        let jest_args = jest.arguments();
        assert_eq!(jest_args["type"], "pwa-node");
        assert_eq!(jest_args["request"], "launch");
        assert_eq!(jest_args["runtimeExecutable"], "npm");
        assert_eq!(jest_args["cwd"], "/worktrees/feat-ui");
        assert_eq!(jest_args["sourceMaps"], true);
        assert_eq!(
            jest_args["runtimeArgs"],
            json!([
                "exec",
                "--",
                "jest",
                "--runInBand",
                "src/App.test.tsx",
                "-t",
                "App mounts"
            ])
        );

        let expected_port = worktree_port(5173, "wt-react-ui").unwrap();
        let browser_launch =
            BrowserDebugConfig::react_worktree(5173, Some("wt-react-ui"), "/worktrees/feat-ui");
        let browser_args = browser_launch.arguments();
        assert_eq!(browser_args["type"], "pwa-chrome");
        assert_eq!(browser_args["request"], "launch");
        assert_eq!(
            browser_args["url"],
            format!("http://localhost:{expected_port}")
        );
        assert_eq!(browser_args["webRoot"], "/worktrees/feat-ui");
        assert_eq!(browser_args["sourceMaps"], true);
        assert_eq!(
            browser_args["resolveSourceMapLocations"],
            json!(["${workspaceFolder}/**", "!**/node_modules/**"])
        );
        assert_eq!(browser_args["skipFiles"], json!(["<node_internals>/**"]));
        assert!(matches!(browser_launch.target(), DebugTarget::Launch(_)));

        let browser_attach = browser_launch.with_attach_port(9222);
        let attach_args = browser_attach.arguments();
        assert_eq!(attach_args["type"], "pwa-chrome");
        assert_eq!(attach_args["request"], "attach");
        assert_eq!(attach_args["port"], 9222);
        assert_eq!(attach_args["webRoot"], "/worktrees/feat-ui");
        assert!(matches!(browser_attach.target(), DebugTarget::Attach(_)));
    }
}
