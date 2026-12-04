//! Language-based selection of standalone language servers.

use std::path::Path;

/// A language server selected for a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanguageServerKind {
    /// TypeScript language server, also used for JavaScript and JSX.
    TypeScript,
}

/// Executable and arguments used to start a language server over stdio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageServerCommand {
    /// Executable resolved through the host `PATH`.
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
        }
    }

    /// Selects the server for a source path, if a supported language is detected.
    #[must_use]
    pub fn for_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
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
            _ => "javascript",
        }
    }

    /// Stdio launch command for this server.
    #[must_use]
    pub fn command(self) -> LanguageServerCommand {
        match self {
            Self::TypeScript => LanguageServerCommand {
                program: "typescript-language-server".to_owned(),
                args: vec!["--stdio".to_owned()],
            },
        }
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
            LanguageServerKind::TypeScript.command(),
            LanguageServerCommand {
                program: "typescript-language-server".to_owned(),
                args: vec!["--stdio".to_owned()],
            }
        );
    }

    #[test]
    fn server_kind_matches_only_its_selected_documents() {
        let server = LanguageServerKind::TypeScript;
        assert!(server.supports_path(Path::new("src/app.tsx")));
        assert!(!server.supports_path(Path::new("lib/main.dart")));
        assert!(!server.supports_path(Path::new("src/Main.java")));
    }
}
