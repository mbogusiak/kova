//! Multi-runtime Debug Adapter Protocol support (`KOVA-104`): JVM (`java-debug`),
//! Node.js (`js-debug`), and Dart / Flutter (`dart debug_adapter`), plus clear actionable
//! unavailable diagnostics when an adapter endpoint is not configured.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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
                "Node.js debug adapter not available: start a Node DAP server \
                 (for example `vscode-js-debug`) and set {NODE_DAP_ADAPTER_ENV}=host:port"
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

/// `launch` configuration for a Node.js / TypeScript script under `js-debug` (`pwa-node`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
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
            "skipFiles": ["<node_internals>/**"],
        });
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
        };
        let node_args = node.arguments();
        assert_eq!(node_args["type"], "pwa-node");
        assert_eq!(node_args["request"], "launch");
        assert_eq!(node_args["runtimeExecutable"], "npm");
        assert_eq!(node_args["cwd"], "/work");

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
            DebugAdapterKind::Dart
                .unavailable_message()
                .contains(DART_DAP_ADAPTER_ENV)
        );
    }
}
