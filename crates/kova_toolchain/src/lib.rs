//! `kova_toolchain` — Omakase toolchain manager: JDK detection, `jdt.ls`, Lombok, Vineflower and `java-debug`.
//!
//! This crate belongs to the **Headless Core**: it must compile and pass its
//! tests without any windowing or GPU dependency (enforced by KOVA-003).

pub mod download;
pub mod env;
pub mod error;
pub mod java_debug;
pub mod jdk;
pub mod jdtls;
pub mod node;
pub mod omakase;
pub mod updater;
pub mod vineflower;

pub use download::{
    ArchiveFormat, ArtifactTransport, DEFAULT_MAX_JDK_UNPACKED_BYTES,
    DEFAULT_MAX_TOOL_UNPACKED_BYTES, ProgressCallback, ProgressEvent, ReqwestTransport,
    extract_archive_safe, verify_sha256_file,
};
pub use env::{
    DartLanguageServerCommand, DartSdk, DartSdkKind, ToolchainEnv, ToolchainEnvOptions,
    build_augmented_path, discover_dart_sdk, resolve_executable, resolve_toolchain_env,
};
pub use error::ToolchainError;
pub use java_debug::{JavaDebugAdapter, JavaDebugStatus, ensure_java_debug, java_debug_status};
pub use jdk::{
    JDTLS_MIN_JAVA_MAJOR, JavaVersion, JdkDiscoveryRoots, JdkInstallation, JdkRequirement,
    JdkSource, JdkVendor, ReleaseMetadata, SystemJvmRoot, TemurinAsset, TemurinClient,
    TemurinPlatform, discover_jdks, inspect_jdk_dir, parse_jdk_requirement, parse_release_file,
    provision_temurin, select_project_jdk, select_tool_runtime_jdk,
};
pub use jdtls::{JdtlsLaunchOptions, JdtlsLaunchSpec, build_jdtls_launch_spec};
pub use node::{
    DiscoveredJsTool, JS_DEBUG_PATH_ENV, JsDebugResolution, JsDebugSource, JsProjectTools,
    MAX_MONOREPO_PARENT_LEVELS, NodeJsToolKind, TsLanguageServerResolution, TsLanguageServerSource,
    build_node_tool_path, build_node_tool_path_with_env, discover_js_project_tools,
    discover_js_project_tools_with_env, discover_local_node_bin, discover_node_bin_dirs,
    discover_node_bin_dirs_with_path, discover_project_tsserver, ensure_omakase_ts_language_server,
    ensure_omakase_ts_language_server_with_env, omakase_js_debug_dir, omakase_ts_lsp_dir,
    resolve_js_debug, resolve_js_debug_with_env, resolve_ts_language_server,
    resolve_ts_language_server_with_env,
};
pub use omakase::{
    InstalledJdtlsPaths, InstalledOmakaseState, InstalledToolRecord, OmakaseManager,
    OmakaseManifest, OmakasePackageFormat, OmakaseTool, OmakaseToolkit, PinnedArtifactSpec,
};
pub use updater::{
    AvailableUpdate, DEFAULT_UPDATE_MANIFEST_URL, InstallTarget, RelaunchSpec, ReleaseArtifact,
    ReleaseManifest, SemVer, UpdateCheckResult, UpdateError, UpdateProgress, UpdateTarget, Updater,
    UpdaterConfig, build_relaunch_command, spawn_relaunch,
};
pub use vineflower::{
    DecompileResult, DecompileTarget, VineflowerDecompiler, decompile_with_javap_fallback,
    discover_vineflower_decompiler,
};

/// Name of this crate as declared in its `Cargo.toml`.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::CRATE_NAME;

    #[test]
    fn crate_name_matches_manifest() {
        assert_eq!(CRATE_NAME, "kova_toolchain");
    }

    #[test]
    fn inherits_workspace_license() {
        assert_eq!(env!("CARGO_PKG_LICENSE"), "MIT OR Apache-2.0");
    }
}
