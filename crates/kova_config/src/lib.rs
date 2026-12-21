//! `kova_config` — Omarchy path resolution and lossless `toml_edit`
//! configuration management for `settings.toml` and `kova.toml`.
//!
//! This crate belongs to the **Headless Core**: it must compile and pass its
//! tests without any windowing or GPU dependency (enforced by KOVA-003).

pub mod databases;
pub mod document;
pub mod model;
pub mod paths;
pub mod process_boundary;
pub mod project;
pub mod project_watcher;
pub mod run_config;
pub mod secret_policy;
pub mod watcher;

pub use databases::{
    ConnectionProfile, ConnectionScope, DatabaseDialect, DatabasesDocument, DbDriverIsolationMode,
    DbDriverLifecyclePolicy, EnvironmentTag, PasswordStorage, PoolConfig, SshAuthMethod,
    SshTunnelConfig, SslConfig, SslMode,
};
pub use document::SettingsDocument;
pub use model::{
    ConfigError, EditorSettings, JvmSettings, KeymapPreset, KovaSettings, SettingUpdate,
    TerminalSettings, UiSettings, UpdatesSettings,
};
pub use paths::{KovaPaths, PathsError};
pub use process_boundary::{
    ChildProcessEnvironment, ProcessBoundaryError, WorktreePathBoundary, redact_sensitive_text,
    worktree_port, worktree_port_offset,
};
pub use project::{
    EffectiveConfig, ProjectBuildTool, ProjectConfig, ProjectConfigDocument,
    ProjectEditorOverrides, ProjectHttpConfig, ProjectJvmOverrides, ProjectWorktreeConfig,
    RunConfigKind, RunConfiguration, WorkspaceModuleConfig,
};
pub use project_watcher::{
    DEFAULT_PROJECT_FS_DEBOUNCE, ProjectFsEventReceiver, ProjectFsWatcher,
    is_relevant_workspace_event,
};
pub use secret_policy::{
    contains_url_credentials, is_secret_key_name, is_secret_reference,
    validate_git_remote_url_no_credentials, validate_no_plaintext_secrets_in_toml,
};
pub use watcher::{
    ConfigReloadEvent, ConfigWatcher, ConfigWatcherHandle, ConfigWatcherOptions, LiveConfigState,
    ReloadTarget, WatcherError,
};

/// Name of this crate as declared in its `Cargo.toml`.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::CRATE_NAME;

    #[test]
    fn crate_name_matches_manifest() {
        assert_eq!(CRATE_NAME, "kova_config");
    }

    #[test]
    fn inherits_workspace_license() {
        assert_eq!(env!("CARGO_PKG_LICENSE"), "MIT OR Apache-2.0");
    }
}
