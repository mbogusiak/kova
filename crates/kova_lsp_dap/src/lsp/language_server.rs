//! Language-based selection of standalone language servers.

use std::ffi::OsStr;
use std::path::Path;

use kova_toolchain::{ToolchainEnvOptions, discover_dart_sdk, resolve_toolchain_env};

/// A language server selected for a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanguageServerKind {
    /// TypeScript language server, also used for JavaScript and JSX.
    TypeScript,
    /// Dart analysis server, also used for Flutter projects.
    Dart,
}

/// Executable and arguments used to start a language server over stdio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageServerCommand {
    /// Executable used to launch the selected server.
    pub program: String,
    /// Arguments passed before the JSON-RPC stream starts.
    pub args: Vec<String>,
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

    /// Stdio launch command for this server. Dart launch requires a detected project SDK.
    ///
    /// # Errors
    /// Returns an error when the Dart/Flutter SDK or its bundled language-server executable is
    /// unavailable for the project.
    pub fn command(self, project_root: &Path) -> Result<LanguageServerCommand, String> {
        match self {
            Self::TypeScript => Ok(LanguageServerCommand {
                program: "typescript-language-server".to_owned(),
                args: vec!["--stdio".to_owned()],
            }),
            Self::Dart => {
                let toolchain = resolve_toolchain_env(&ToolchainEnvOptions {
                    project_root: Some(project_root.to_path_buf()),
                    ..ToolchainEnvOptions::default()
                });
                Self::dart_command(project_root, &toolchain.path)
            }
        }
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
        Ok(LanguageServerCommand {
            program: command.program.display().to_string(),
            args: command.args,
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
    fn typescript_server_uses_stdio_command() {
        assert_eq!(
            LanguageServerKind::TypeScript.command(Path::new(".")),
            Ok(LanguageServerCommand {
                program: "typescript-language-server".to_owned(),
                args: vec!["--stdio".to_owned()],
            })
        );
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
