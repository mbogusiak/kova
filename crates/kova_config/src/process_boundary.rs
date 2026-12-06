//! Filesystem and child-process boundaries for an individual physical worktree.

use std::collections::BTreeMap;
use std::env;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// A failure while validating a worktree path or child-process environment.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProcessBoundaryError {
    /// The worktree root or an allowlisted symlink root is not an existing directory.
    #[error("worktree boundary root is not an existing directory: `{0}`")]
    InvalidRoot(PathBuf),
    /// A relative worktree path contains a root, current-directory, or parent component.
    #[error("unsafe relative worktree path: `{0}`")]
    UnsafeRelativePath(PathBuf),
    /// A path resolves outside the worktree and all explicitly allowed symlink roots.
    #[error("path `{path}` resolves outside the worktree boundary")]
    OutsideBoundary {
        /// Rejected candidate path.
        path: PathBuf,
    },
    /// A path could not be resolved because of a filesystem error.
    #[error("cannot resolve path `{path}`: {message}")]
    ResolvePath {
        /// Path that failed to resolve.
        path: PathBuf,
        /// Underlying filesystem error text.
        message: String,
    },
    /// An environment variable name is malformed or contains a secret-like name.
    #[error("child environment variable `{0}` is not permitted")]
    DisallowedEnvironmentVariable(String),
}

/// Canonical worktree root plus explicit external roots allowed through symlinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreePathBoundary {
    root: PathBuf,
    allowed_symlink_roots: Vec<PathBuf>,
}

impl WorktreePathBoundary {
    /// Creates a boundary from an existing worktree root and explicit symlink target roots.
    ///
    /// # Errors
    /// Returns [`ProcessBoundaryError::InvalidRoot`] if any root is not a directory.
    pub fn new(
        root: &Path,
        allowed_symlink_roots: &[PathBuf],
    ) -> Result<Self, ProcessBoundaryError> {
        let root = canonical_directory(root)?;
        let mut allowed = Vec::with_capacity(allowed_symlink_roots.len());
        for path in allowed_symlink_roots {
            let canonical = canonical_directory(path)?;
            if canonical != root && !canonical.starts_with(&root) && !allowed.contains(&canonical) {
                allowed.push(canonical);
            }
        }
        Ok(Self {
            root,
            allowed_symlink_roots: allowed,
        })
    }

    /// Returns the canonical physical worktree root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the canonical external roots explicitly allowlisted for symlinks.
    #[must_use]
    pub fn allowed_symlink_roots(&self) -> &[PathBuf] {
        &self.allowed_symlink_roots
    }

    /// Resolves an existing path, rejecting traversal and non-allowlisted symlink escapes.
    ///
    /// Relative paths are interpreted from the worktree root and must contain only normal
    /// components. Absolute paths are accepted only when their physical target is in the
    /// worktree or an explicitly allowed symlink root.
    ///
    /// # Errors
    /// Returns an error for traversal, missing targets, or paths outside this boundary.
    pub fn resolve_existing(&self, path: &Path) -> Result<PathBuf, ProcessBoundaryError> {
        if !path.is_absolute() && !is_normal_relative_path(path) {
            return Err(ProcessBoundaryError::UnsafeRelativePath(path.to_path_buf()));
        }
        if path.is_absolute()
            && path
                .components()
                .any(|component| component == Component::ParentDir)
        {
            return Err(ProcessBoundaryError::UnsafeRelativePath(path.to_path_buf()));
        }
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        let canonical = std::fs::canonicalize(&candidate).map_err(|error| {
            ProcessBoundaryError::ResolvePath {
                path: candidate.clone(),
                message: error.to_string(),
            }
        })?;
        self.ensure_allowed(&canonical, path)?;
        Ok(canonical)
    }

    /// Resolves a relative path intended for creation, checking its existing parent boundary.
    ///
    /// Existing targets are validated as existing paths. Missing final or intermediate components
    /// are allowed as long as the deepest existing ancestor resolves inside the boundary; a
    /// dangling symlink is rejected rather than being treated as an ordinary missing file.
    ///
    /// # Errors
    /// Returns an error for traversal, an unsafe parent, or a dangling target symlink.
    pub fn resolve_for_creation(
        &self,
        relative_path: &Path,
    ) -> Result<PathBuf, ProcessBoundaryError> {
        if !is_normal_relative_path(relative_path) {
            return Err(ProcessBoundaryError::UnsafeRelativePath(
                relative_path.to_path_buf(),
            ));
        }
        let candidate = self.root.join(relative_path);
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => self.resolve_existing(relative_path),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let mut existing_ancestor = candidate.as_path();
                let mut missing_tail = Vec::new();
                loop {
                    match std::fs::symlink_metadata(existing_ancestor) {
                        Ok(_) => break,
                        Err(err) if err.kind() == ErrorKind::NotFound => {
                            let Some(name) = existing_ancestor.file_name() else {
                                return Err(ProcessBoundaryError::UnsafeRelativePath(
                                    relative_path.to_path_buf(),
                                ));
                            };
                            missing_tail.push(name.to_os_string());
                            let Some(parent) = existing_ancestor.parent() else {
                                return Err(ProcessBoundaryError::UnsafeRelativePath(
                                    relative_path.to_path_buf(),
                                ));
                            };
                            existing_ancestor = parent;
                        }
                        Err(err) => {
                            return Err(ProcessBoundaryError::ResolvePath {
                                path: existing_ancestor.to_path_buf(),
                                message: err.to_string(),
                            });
                        }
                    }
                }
                let canonical_ancestor =
                    std::fs::canonicalize(existing_ancestor).map_err(|error| {
                        ProcessBoundaryError::ResolvePath {
                            path: existing_ancestor.to_path_buf(),
                            message: error.to_string(),
                        }
                    })?;
                self.ensure_allowed(&canonical_ancestor, relative_path)?;
                let mut resolved = canonical_ancestor;
                for component in missing_tail.into_iter().rev() {
                    resolved.push(component);
                }
                Ok(resolved)
            }
            Err(error) => Err(ProcessBoundaryError::ResolvePath {
                path: candidate,
                message: error.to_string(),
            }),
        }
    }

    fn ensure_allowed(
        &self,
        canonical: &Path,
        requested: &Path,
    ) -> Result<(), ProcessBoundaryError> {
        if canonical.starts_with(&self.root)
            || self
                .allowed_symlink_roots
                .iter()
                .any(|root| canonical.starts_with(root))
        {
            Ok(())
        } else {
            Err(ProcessBoundaryError::OutsideBoundary {
                path: requested.to_path_buf(),
            })
        }
    }
}

/// Explicit environment map for a child process; callers should clear inherited variables
/// before applying [`Self::variables`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChildProcessEnvironment {
    variables: BTreeMap<String, String>,
}

const INHERITED_ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "JAVA_HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "ANDROID_HOME",
    "ANDROID_SDK_ROOT",
    "FLUTTER_ROOT",
    "PUB_CACHE",
    "SSH_AUTH_SOCK",
    "SYSTEMROOT",
    "WINDIR",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
];

impl ChildProcessEnvironment {
    /// Builds a child environment from an explicit safe inherited-variable allowlist and caller
    /// overrides. Secret-like override names are rejected.
    ///
    /// # Errors
    /// Returns [`ProcessBoundaryError::DisallowedEnvironmentVariable`] for an invalid or
    /// secret-like override name.
    pub fn from_process(
        overrides: &BTreeMap<String, String>,
    ) -> Result<Self, ProcessBoundaryError> {
        Self::with_lookup(overrides, |name| env::var(name).ok())
    }

    /// Deterministic variant of [`Self::from_process`] for tests and injected host environments.
    ///
    /// # Errors
    /// Returns [`ProcessBoundaryError::DisallowedEnvironmentVariable`] for an invalid or
    /// secret-like override name.
    pub fn with_lookup<F>(
        overrides: &BTreeMap<String, String>,
        mut lookup: F,
    ) -> Result<Self, ProcessBoundaryError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut variables = BTreeMap::new();
        for name in INHERITED_ENV_ALLOWLIST {
            if let Some(value) = lookup(name) {
                variables.insert((*name).to_owned(), value);
            }
        }
        for (name, value) in overrides {
            if !is_valid_environment_name(name) || is_secret_environment_name(name) {
                return Err(ProcessBoundaryError::DisallowedEnvironmentVariable(
                    name.clone(),
                ));
            }
            variables.insert(name.clone(), value.clone());
        }
        Ok(Self { variables })
    }

    /// Returns the fully resolved environment map to apply after clearing inherited variables.
    #[must_use]
    pub const fn variables(&self) -> &BTreeMap<String, String> {
        &self.variables
    }
}

/// Returns a deterministic non-zero port offset in `1..=999` for a worktree ID.
#[must_use]
pub fn worktree_port_offset(worktree_id: &str) -> u16 {
    let tail = worktree_id
        .rsplit(|character: char| !character.is_ascii_hexdigit())
        .next()
        .unwrap_or_default();
    let hash_tail = tail.get(tail.len().saturating_sub(8)..).unwrap_or_default();
    let seed = u32::from_str_radix(hash_tail, 16).unwrap_or_else(|_| {
        worktree_id.bytes().fold(2_166_136_261_u32, |hash, byte| {
            hash.wrapping_mul(16_777_619) ^ u32::from(byte)
        })
    });
    u16::try_from(seed % 999 + 1).unwrap_or(1)
}

/// Returns `base_port + worktree_port_offset(worktree_id)` if it fits in a TCP port.
#[must_use]
pub fn worktree_port(base_port: u16, worktree_id: &str) -> Option<u16> {
    base_port.checked_add(worktree_port_offset(worktree_id))
}

/// Replaces values following common secret-bearing key names or URL credentials in diagnostic
/// and process output.
#[must_use]
pub fn redact_sensitive_text(input: &str) -> String {
    let mut output = redact_url_credentials(input);
    for marker in [
        "password",
        "passwd",
        "token",
        "secret",
        "api_key",
        "api-key",
        "apikey",
        "access_key",
        "access-key",
        "client_secret",
        "private_key",
        "credential",
        "authorization",
    ] {
        let mut cursor = 0;
        while let Some(relative) = output[cursor..].to_ascii_lowercase().find(marker) {
            let start = cursor + relative;
            let after_marker = start + marker.len();
            let rest = &output[after_marker..];

            let mut offset = 0;
            let rest_bytes = rest.as_bytes();
            if rest_bytes
                .first()
                .is_some_and(|byte| *byte == b'"' || *byte == b'\'')
            {
                offset += 1;
            }
            while rest_bytes
                .get(offset)
                .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
            {
                offset += 1;
            }
            let Some(delimiter) = rest[offset..].chars().next() else {
                break;
            };
            if delimiter != '=' && delimiter != ':' {
                cursor = after_marker;
                continue;
            }
            offset += delimiter.len_utf8();
            while rest_bytes
                .get(offset)
                .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
            {
                offset += 1;
            }

            let mut value_start_abs = after_marker + offset;
            let opening_quote = output[value_start_abs..]
                .chars()
                .next()
                .filter(|character| matches!(character, '"' | '\''));
            if let Some(quote) = opening_quote {
                value_start_abs += quote.len_utf8();
            }

            let tail = &output[value_start_abs..];
            if marker == "authorization" {
                let lower_tail = tail.to_ascii_lowercase();
                if lower_tail.starts_with("bearer ") {
                    value_start_abs += "Bearer ".len();
                } else if lower_tail.starts_with("basic ") {
                    value_start_abs += "Basic ".len();
                }
            }

            let value = &output[value_start_abs..];
            let value_end = if let Some(quote) = opening_quote {
                value
                    .char_indices()
                    .find(|(_, character)| {
                        *character == quote || *character == '\n' || *character == '\r'
                    })
                    .map_or(value.len(), |(index, _)| index)
            } else {
                value
                    .char_indices()
                    .find(|(_, character)| {
                        character.is_ascii_whitespace()
                            || matches!(character, ',' | ';' | '"' | '\'' | '}' | ']')
                    })
                    .map_or(value.len(), |(index, _)| index)
            };

            if value_end == 0 {
                cursor = value_start_abs;
                continue;
            }
            if &value[..value_end] == "[REDACTED]" {
                cursor = value_start_abs + value_end;
                continue;
            }
            output.replace_range(value_start_abs..value_start_abs + value_end, "[REDACTED]");
            cursor = value_start_abs + "[REDACTED]".len();
        }
    }
    output
}

fn redact_url_credentials(input: &str) -> String {
    let mut output = input.to_owned();
    let mut cursor = 0;
    while let Some(rel_scheme) = output[cursor..].find("://") {
        let authority_start = cursor + rel_scheme + 3;
        let rest = &output[authority_start..];
        let authority_end = rest
            .char_indices()
            .find(|(_, character)| {
                character.is_ascii_whitespace()
                    || matches!(character, '/' | '?' | '#' | '"' | '\'' | ',' | ';')
            })
            .map_or(rest.len(), |(index, _)| index);
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let userinfo = &authority[..at_pos];
            if let Some(colon_pos) = userinfo.find(':') {
                let secret_start = authority_start + colon_pos + 1;
                let secret_end = authority_start + at_pos;
                if secret_start < secret_end && &output[secret_start..secret_end] != "[REDACTED]" {
                    output.replace_range(secret_start..secret_end, "[REDACTED]");
                    cursor = secret_start + "[REDACTED]".len() + 1;
                    continue;
                }
            }
        }
        cursor = authority_start + authority_end;
    }
    output
}

fn canonical_directory(path: &Path) -> Result<PathBuf, ProcessBoundaryError> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|_| ProcessBoundaryError::InvalidRoot(path.to_path_buf()))?;
    if canonical.is_dir() {
        Ok(canonical)
    } else {
        Err(ProcessBoundaryError::InvalidRoot(path.to_path_buf()))
    }
}

fn is_normal_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn is_valid_environment_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['=', '\0'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_secret_environment_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "PRIVATE_KEY",
        "CREDENTIAL",
        "BEARER",
        "AUTHORIZATION",
    ]
    .iter()
    .any(|marker| upper.contains(marker))
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "boundary tests use expectations to make security invariants explicit"
)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use tempfile::TempDir;

    use super::{
        ChildProcessEnvironment, ProcessBoundaryError, WorktreePathBoundary, redact_sensitive_text,
        worktree_port, worktree_port_offset,
    };

    #[test]
    fn rejects_parent_traversal_and_external_symlinks_by_default() {
        let temp = TempDir::new().expect("temporary directory");
        let root = temp.path().join("worktree");
        std::fs::create_dir_all(root.join("src")).expect("worktree source");
        let outside = temp.path().join("secret.txt");
        std::fs::write(&outside, "secret").expect("outside file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("src/secret.txt")).expect("symlink");
        let boundary = WorktreePathBoundary::new(&root, &[]).expect("boundary");

        assert!(matches!(
            boundary.resolve_existing(Path::new("../secret.txt")),
            Err(ProcessBoundaryError::UnsafeRelativePath(_))
        ));
        assert!(matches!(
            boundary.resolve_existing(&root.join("../secret.txt")),
            Err(ProcessBoundaryError::UnsafeRelativePath(_))
        ));
        #[cfg(unix)]
        assert!(matches!(
            boundary.resolve_existing(Path::new("src/secret.txt")),
            Err(ProcessBoundaryError::OutsideBoundary { .. })
        ));
    }

    #[test]
    fn explicitly_allowlisted_symlink_root_is_resolvable_but_not_write_traversable() {
        let temp = TempDir::new().expect("temporary directory");
        let root = temp.path().join("worktree");
        let external = temp.path().join("shared");
        std::fs::create_dir_all(root.join("src")).expect("worktree");
        std::fs::create_dir_all(&external).expect("shared root");
        let shared_file = external.join("Shared.rs");
        std::fs::write(&shared_file, "pub struct Shared;").expect("shared file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, root.join("vendor")).expect("allowed symlink");
        let boundary =
            WorktreePathBoundary::new(&root, std::slice::from_ref(&external)).expect("boundary");

        assert_eq!(boundary.allowed_symlink_roots().len(), 1);
        #[cfg(unix)]
        assert_eq!(
            boundary
                .resolve_existing(Path::new("vendor/Shared.rs"))
                .expect("allowlisted target"),
            shared_file.canonicalize().expect("canonical shared file")
        );
        assert!(
            boundary
                .resolve_for_creation(Path::new("../shared/new.rs"))
                .is_err()
        );
    }

    #[test]
    fn creation_path_allows_nested_worktree_dirs_and_rejects_dangling_symlinks() {
        let temp = TempDir::new().expect("temporary directory");
        let root = temp.path().join("worktree");
        std::fs::create_dir_all(&root).expect("worktree");
        let boundary = WorktreePathBoundary::new(&root, &[]).expect("boundary");

        let nested = boundary
            .resolve_for_creation(Path::new("src/nested/new_file.rs"))
            .expect("nested creation path");
        assert_eq!(nested, boundary.root().join("src/nested/new_file.rs"));

        #[cfg(unix)]
        {
            let missing_outside = temp.path().join("never_created.txt");
            std::os::unix::fs::symlink(&missing_outside, root.join("dangling.txt"))
                .expect("dangling symlink");
            assert!(
                boundary
                    .resolve_for_creation(Path::new("dangling.txt"))
                    .is_err()
            );
        }
    }

    #[test]
    fn child_environment_keeps_allowlisted_values_and_rejects_secret_overrides() {
        let mut overrides = BTreeMap::new();
        overrides.insert("JAVA_HOME".to_owned(), "/jdk".to_owned());
        overrides.insert("APP_MODE".to_owned(), "test".to_owned());
        let environment = ChildProcessEnvironment::with_lookup(&overrides, |name| match name {
            "HOME" => Some("/home/user".to_owned()),
            "PATH" => Some("/usr/bin".to_owned()),
            "OPENAI_API_KEY" | "AWS_SECRET_ACCESS_KEY" => Some("must-not-inherit".to_owned()),
            _ => None,
        })
        .expect("sanitized environment");
        assert_eq!(
            environment.variables().get("HOME").map(String::as_str),
            Some("/home/user")
        );
        assert_eq!(
            environment.variables().get("APP_MODE").map(String::as_str),
            Some("test")
        );
        assert!(!environment.variables().contains_key("OPENAI_API_KEY"));
        assert!(
            !environment
                .variables()
                .contains_key("AWS_SECRET_ACCESS_KEY")
        );

        overrides.insert("SERVICE_TOKEN".to_owned(), "sensitive".to_owned());
        assert!(matches!(
            ChildProcessEnvironment::with_lookup(&overrides, |_| None),
            Err(ProcessBoundaryError::DisallowedEnvironmentVariable(_))
        ));
    }

    #[test]
    fn worktree_ports_are_stable_bounded_and_overflow_safe() {
        let id = "000000000000000000000000000000ab";
        let other = "000000000000000000000000000000cd";
        let offset = worktree_port_offset(id);
        assert!((1..=999).contains(&offset));
        assert_eq!(worktree_port_offset(id), offset);
        assert_ne!(worktree_port_offset(other), offset);
        assert_eq!(worktree_port(10_000, id), Some(10_000 + offset));
        assert_eq!(worktree_port(u16::MAX, id), None);
    }

    #[test]
    fn redacts_secret_assignments_json_authorization_and_url_credentials() {
        let output = redact_sensitive_text(
            r#"password=hunter2 token: abc "api_key": "sk-live-123" Authorization: Bearer xyz https://alice:topsecret@example.com/repo.git ok=plain"#,
        );
        assert!(!output.contains("hunter2"), "password leaked: {output}");
        assert!(!output.contains("abc"), "token leaked: {output}");
        assert!(!output.contains("sk-live-123"), "api_key leaked: {output}");
        assert!(!output.contains("xyz"), "bearer leaked: {output}");
        assert!(
            !output.contains("topsecret"),
            "url password leaked: {output}"
        );
        assert!(output.contains("Authorization: Bearer [REDACTED]"));
        assert!(output.contains("https://alice:[REDACTED]@example.com/repo.git"));
        assert!(output.contains("ok=plain"));
    }
}
