//! Language-based selection of standalone language servers.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use kova_config::KovaPaths;
use kova_toolchain::{
    ToolchainEnvOptions, TsLanguageServerResolution, discover_dart_sdk, resolve_toolchain_env,
    resolve_ts_language_server, resolve_ts_language_server_with_env,
};
use serde_json::{Value, json};

/// A language server selected for a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanguageServerKind {
    /// TypeScript language server, also used for JavaScript and JSX.
    TypeScript,
    /// Dart analysis server, also used for Flutter projects.
    Dart,
}

/// Executable, arguments, environment, and initialization options used to start a language
/// server over stdio.
#[derive(Debug, Clone, PartialEq)]
pub struct LanguageServerCommand {
    /// Executable used to launch the selected server.
    pub program: String,
    /// Arguments passed before the JSON-RPC stream starts.
    pub args: Vec<String>,
    /// Environment variable overrides injected into the spawned process (e.g. augmented `PATH`).
    pub env: BTreeMap<String, String>,
    /// Optional LSP `initializationOptions` payload (e.g. `{"tsserver": {"path": ...}}`).
    pub initialization_options: Value,
}

impl LanguageServerKind {
    /// Human-readable language label used in UI status messages.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TypeScript => "JavaScript/TypeScript",
            Self::Dart => "Dart",
        }
    }

    /// Selects the server for a source path, if a supported language is detected.
    #[must_use]
    pub fn for_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        if extension == "dart" {
            return Some(Self::Dart);
        }
        matches!(
            extension.as_str(),
            "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs"
        )
        .then_some(Self::TypeScript)
    }

    /// Returns whether this server kind owns `path` according to the shared selector.
    #[must_use]
    pub fn supports_path(self, path: &Path) -> bool {
        Self::for_path(path) == Some(self)
    }

    /// LSP language identifier expected by the selected server.
    #[must_use]
    pub fn language_id(self, path: &Path) -> &'static str {
        match path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("jsx") => "javascriptreact",
            Some("tsx") => "typescriptreact",
            Some("ts") => "typescript",
            Some("dart") => "dart",
            _ => "javascript",
        }
    }

    /// Stdio launch command for this server.
    ///
    /// - `TypeScript`: resolves `typescript-language-server` via project-local `node_modules/.bin`,
    ///   Kova's Omakase cache, or discovered Node toolchains (PATH/Volta/fnm/nvm/asdf/mise/Homebrew),
    ///   injecting an augmented `PATH` containing `node` and `initializationOptions.tsserver.path`
    ///   when a project-local `tsserver.js` is present.
    /// - `Dart`: requires a detected project Dart/Flutter SDK.
    ///
    /// # Errors
    /// Returns an error when the required language server or SDK cannot be located for the project.
    pub fn command(self, project_root: &Path) -> Result<LanguageServerCommand, String> {
        match self {
            Self::TypeScript => {
                let paths = KovaPaths::resolve().map_err(|err| {
                    format!("failed to resolve Kova cache paths for TypeScript LSP: {err}")
                })?;
                let resolution = resolve_ts_language_server(project_root, &paths, &[])
                    .ok_or_else(Self::typescript_missing_error)?;
                Ok(Self::typescript_command_from_resolution(&resolution))
            }
            Self::Dart => {
                let toolchain = resolve_toolchain_env(&ToolchainEnvOptions {
                    project_root: Some(project_root.to_path_buf()),
                    ..ToolchainEnvOptions::default()
                });
                Self::dart_command(project_root, &toolchain.path)
            }
        }
    }

    /// Builds a TypeScript LSP launch command from an explicit [`TsLanguageServerResolution`].
    #[must_use]
    pub fn typescript_command_from_resolution(
        resolution: &TsLanguageServerResolution,
    ) -> LanguageServerCommand {
        let mut env = BTreeMap::new();
        if !resolution.augmented_path.is_empty() {
            env.insert(
                "PATH".to_owned(),
                resolution.augmented_path.to_string_lossy().into_owned(),
            );
        }
        let initialization_options =
            resolution
                .tsserver_path
                .as_ref()
                .map_or(Value::Null, |path| {
                    json!({
                        "tsserver": {
                            "path": path.to_string_lossy(),
                        }
                    })
                });
        LanguageServerCommand {
            program: resolution.program.display().to_string(),
            args: vec!["--stdio".to_owned()],
            env,
            initialization_options,
        }
    }

    /// Deterministic, environment-injectable variant of TypeScript LSP command resolution for tests.
    ///
    /// # Errors
    /// Returns an error when `typescript-language-server` cannot be resolved in the supplied
    /// project, Omakase cache, or Node bin directories.
    pub fn typescript_command_with_env(
        project_root: &Path,
        paths: &KovaPaths,
        extra_bin_dirs: &[PathBuf],
        home: Option<&Path>,
        base_path: Option<&OsStr>,
    ) -> Result<LanguageServerCommand, String> {
        let resolution = resolve_ts_language_server_with_env(
            project_root,
            paths,
            extra_bin_dirs,
            home,
            base_path,
        )
        .ok_or_else(Self::typescript_missing_error)?;
        Ok(Self::typescript_command_from_resolution(&resolution))
    }

    fn typescript_missing_error() -> String {
        "typescript-language-server was not found in project node_modules, Kova Omakase cache, or Node toolchains (PATH, Volta, fnm, nvm, Homebrew). Install Node.js/npm or run `npm install -g typescript-language-server typescript`.".to_owned()
    }

    fn dart_command(
        project_root: &Path,
        augmented_path: &OsStr,
    ) -> Result<LanguageServerCommand, String> {
        let sdk = discover_dart_sdk(project_root, augmented_path)
            .ok_or_else(|| "Dart or Flutter SDK was not found for this project".to_owned())?;
        let command = sdk
            .language_server_command()
            .ok_or_else(|| "Dart language server executable was not found in the SDK".to_owned())?;
        let mut env = BTreeMap::new();
        if !augmented_path.is_empty() {
            env.insert(
                "PATH".to_owned(),
                augmented_path.to_string_lossy().into_owned(),
            );
        }
        Ok(LanguageServerCommand {
            program: command.program.display().to_string(),
            args: command.args,
            env,
            initialization_options: Value::Null,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_javascript_and_typescript_extensions_with_lsp_ids() {
        for (name, id) in [
            ("main.js", "javascript"),
            ("main.jsx", "javascriptreact"),
            ("main.ts", "typescript"),
            ("main.tsx", "typescriptreact"),
            ("main.mjs", "javascript"),
            ("main.cjs", "javascript"),
        ] {
            let path = Path::new(name);
            let server = LanguageServerKind::for_path(path);
            assert_eq!(server, Some(LanguageServerKind::TypeScript));
            assert_eq!(server.map(|kind| kind.language_id(path)), Some(id));
        }
        assert_eq!(LanguageServerKind::for_path(Path::new("main.rs")), None);
    }

    #[test]
    fn typescript_server_passes_augmented_path_and_project_tsserver_init_options() {
        use std::fs;

        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = KovaPaths::from_roots(
            tmp.path().join("config"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
        )
        .expect("test KovaPaths");
        let project = tmp.path().join("ccp-front");
        let local_bin = project.join("node_modules/.bin");
        let ts_lsp = local_bin.join(if cfg!(windows) {
            "typescript-language-server.cmd"
        } else {
            "typescript-language-server"
        });
        let tsserver = project.join("node_modules/typescript/lib/tsserver.js");
        let node_dir = tmp.path().join("home/.nvm/versions/node/v22.5.0/bin");
        let node_bin = node_dir.join(if cfg!(windows) { "node.exe" } else { "node" });

        fs::create_dir_all(&local_bin).expect("local bin");
        fs::create_dir_all(tsserver.parent().expect("tsserver parent")).expect("tsserver dir");
        fs::create_dir_all(&node_dir).expect("node dir");
        fs::write(&ts_lsp, "#!/bin/sh\nexit 0\n").expect("write ts-lsp");
        fs::write(&tsserver, "// tsserver").expect("write tsserver");
        fs::write(&node_bin, "#!/bin/sh\nexit 0\n").expect("write node");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for exec in [&ts_lsp, &node_bin] {
                fs::set_permissions(exec, fs::Permissions::from_mode(0o755))
                    .expect("chmod executable");
            }
        }

        let command = LanguageServerKind::typescript_command_with_env(
            &project,
            &paths,
            &[],
            Some(&tmp.path().join("home")),
            Some(OsStr::new("/usr/bin:/bin")),
        )
        .expect("TypeScript command should resolve");

        assert_eq!(PathBuf::from(&command.program), ts_lsp);
        assert_eq!(command.args, vec!["--stdio".to_owned()]);
        assert_eq!(
            command.initialization_options,
            json!({
                "tsserver": {
                    "path": tsserver.to_string_lossy(),
                }
            })
        );
        let env_path = command.env.get("PATH").expect("augmented PATH present");
        let path_entries: Vec<PathBuf> = std::env::split_paths(env_path).collect();
        assert_eq!(path_entries.first(), Some(&node_dir));
    }

    #[test]
    fn server_kind_matches_only_its_selected_documents() {
        let server = LanguageServerKind::TypeScript;
        assert!(server.supports_path(Path::new("src/app.tsx")));
        assert!(!server.supports_path(Path::new("lib/main.dart")));
        assert!(!server.supports_path(Path::new("src/Main.java")));
    }

    #[test]
    fn routes_dart_to_dart_language_server_identifier() {
        let path = Path::new("lib/main.dart");
        let kind = LanguageServerKind::for_path(path);
        assert_eq!(kind, Some(LanguageServerKind::Dart));
        assert_eq!(kind.map(|kind| kind.language_id(path)), Some("dart"));
        assert!(LanguageServerKind::Dart.supports_path(path));
    }

    #[test]
    fn dart_server_requires_a_detectable_project_sdk() {
        let project = tempfile::tempdir().expect("temporary project directory");
        assert!(LanguageServerKind::Dart.command(project.path()).is_err());
    }

    #[test]
    fn dart_lsp_finds_flutter_sdk_added_to_a_poor_gui_path() {
        use std::fs;
        use std::path::PathBuf;

        use kova_config::KovaSettings;
        use kova_toolchain::{JdkDiscoveryRoots, ToolchainEnvOptions};

        let temporary = tempfile::tempdir().expect("temporary directory");
        let project_root = temporary.path().join("project");
        fs::create_dir_all(&project_root).expect("project directory");
        fs::write(
            project_root.join("pubspec.yaml"),
            "name: gui_flutter_app\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .expect("Flutter pubspec");

        let flutter_root = temporary.path().join("flutter-sdk");
        let flutter_bin = flutter_root.join("bin");
        let flutter = flutter_bin.join(if cfg!(windows) {
            "flutter.exe"
        } else {
            "flutter"
        });
        let dart = flutter_root
            .join("bin/cache/dart-sdk/bin")
            .join(if cfg!(windows) { "dart.exe" } else { "dart" });
        fs::create_dir_all(&flutter_bin).expect("Flutter bin directory");
        fs::create_dir_all(dart.parent().expect("bundled Dart bin directory"))
            .expect("bundled Dart directory");
        fs::write(&flutter, "fake flutter executable").expect("fake Flutter executable");
        fs::write(&dart, "fake Dart executable").expect("fake bundled Dart executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for executable in [&flutter, &dart] {
                fs::set_permissions(executable, fs::Permissions::from_mode(0o755))
                    .expect("make fake SDK executable");
            }
        }

        let toolchain = kova_toolchain::env::resolve_toolchain_env_with_lookup(
            &ToolchainEnvOptions {
                project_root: Some(project_root.clone()),
                extra_path_entries: vec![flutter_bin],
                ..ToolchainEnvOptions::default()
            },
            &JdkDiscoveryRoots::isolated(),
            &KovaSettings::default(),
            |key| match key {
                "PATH" => Some(OsStr::new("/usr/bin:/bin").to_os_string()),
                _ => None,
            },
        );
        let command = LanguageServerKind::dart_command(&project_root, &toolchain.path)
            .expect("extended GUI PATH locates the Flutter SDK");

        assert_eq!(
            PathBuf::from(command.program),
            dart.canonicalize().expect("Dart path")
        );
        assert_eq!(command.args, ["language-server", "--protocol=lsp"]);
    }
}
