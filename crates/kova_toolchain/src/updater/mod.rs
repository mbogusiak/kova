//! Headless Cloudflare R2 self-update engine (`KOVA-072`).
//!
//! Fetches `latest.json`, compares `SemVer` 2.0.0 versions, downloads the platform-matched
//! archive into `~/.cache/kova/updates/`, performs mandatory streaming SHA-256 verification
//! before extraction, atomically replaces the installed macOS `.app` bundle or Linux binary
//! with rollback protection, and builds an injection-safe relaunch command.

pub mod install;
pub mod manifest;
pub mod semver;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kova_config::KovaPaths;
use thiserror::Error;

pub use install::{
    InstallPhase, InstallTarget, RelaunchSpec, StagedUpdate, build_relaunch_command,
    cleanup_stale_backups, ensure_parent_writable, install_from_archive,
    resolve_macos_install_target, spawn_relaunch, stage_from_archive, swap_macos_bundle_with,
};
pub use manifest::{
    DEFAULT_MAX_UPDATE_UNPACKED_BYTES, DEFAULT_UPDATE_BASE_URL, DEFAULT_UPDATE_MANIFEST_URL,
    MAX_UPDATE_ARCHIVE_BYTES, ReleaseArtifact, ReleaseFileEntry, ReleaseManifest, UpdateTarget,
};
pub use semver::{PreReleaseId, SemVer};

use self::install::CleanupDirGuard;
use self::manifest::validate_download_url;
use crate::download::{
    ArtifactTransport, ProgressCallback, ProgressEvent, ReqwestTransport, verify_sha256_file,
};
use crate::error::ToolchainError;

/// Optional environment variable overriding [`DEFAULT_UPDATE_MANIFEST_URL`] for staging/testing.
pub const ENV_UPDATE_MANIFEST_URL: &str = "KOVA_UPDATE_MANIFEST_URL";

/// Optional environment variable disabling startup automatic update checks (`1` / `true`).
pub const ENV_DISABLE_AUTO_UPDATE: &str = "KOVA_DISABLE_AUTO_UPDATE";

static CACHE_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Typed error hierarchy for self-update checks, verification, installation, and relaunch.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum UpdateError {
    /// Host OS or CPU architecture does not have published release artifacts.
    #[error("automatic updates are not supported on {os}/{arch}")]
    UnsupportedPlatform {
        /// Operating system name (`std::env::consts::OS`).
        os: String,
        /// Architecture name (`std::env::consts::ARCH`).
        arch: String,
    },
    /// A version string failed strict `SemVer` 2.0.0 parsing.
    #[error("invalid semantic version `{raw}`: {reason}")]
    InvalidVersion {
        /// Raw input version string.
        raw: String,
        /// Parse failure reason.
        reason: String,
    },
    /// The `latest.json` manifest or one of its artifact URLs/digests failed validation.
    #[error("invalid release manifest: {reason}")]
    InvalidManifest {
        /// Validation failure explanation.
        reason: String,
    },
    /// No release artifact matching the current platform was found in `latest.json`.
    #[error("no release artifact found for {target} in version {version}")]
    ArtifactNotFound {
        /// Release version.
        version: String,
        /// Target platform label.
        target: String,
    },
    /// Network or HTTP failure while fetching the manifest or downloading an artifact.
    #[error("update network request failed for `{url}`: {reason}")]
    Network {
        /// Request URL.
        url: String,
        /// Underlying failure reason.
        reason: String,
    },
    /// Downloaded archive failed mandatory SHA-256 verification and was deleted.
    #[error("SHA-256 verification failed for `{artifact}`: expected {expected}, got {actual}")]
    ChecksumMismatch {
        /// Artifact filename.
        artifact: String,
        /// Expected 64-hex lowercase digest from `latest.json`.
        expected: String,
        /// Actual computed 64-hex lowercase digest.
        actual: String,
    },
    /// Install destination parent directory is not writable by the current user.
    #[error("permission denied updating `{path}`: {hint}")]
    PermissionDenied {
        /// Read-only or protected path.
        path: PathBuf,
        /// Actionable remediation hint for the user.
        hint: String,
    },
    /// Staging, extraction, atomic replacement, or relaunch failed.
    #[error("failed to install update: {reason}")]
    InstallFailed {
        /// Underlying installation error description.
        reason: String,
    },
    /// The check or download was cancelled by the user.
    #[error("update cancelled")]
    Cancelled,
}

/// Configuration for [`Updater`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterConfig {
    /// URL to `latest.json` (defaults to [`DEFAULT_UPDATE_MANIFEST_URL`] or `KOVA_UPDATE_MANIFEST_URL`).
    pub manifest_url: String,
    /// Currently running application `SemVer` (defaults to `CARGO_PKG_VERSION`).
    pub current_version: SemVer,
    /// Target platform used when selecting an artifact from `latest.json`.
    pub target: UpdateTarget,
    /// Directory where downloaded update archives are cached before verification (`~/.cache/kova/updates`).
    pub updates_cache_dir: PathBuf,
    /// Maximum unpacked byte budget during archive extraction.
    pub max_unpacked_bytes: u64,
    /// Whether `http://` URLs are accepted (must stay `false` in production; tests only).
    pub allow_insecure_http: bool,
}

impl UpdaterConfig {
    /// Builds an [`UpdaterConfig`] from the current environment and Omarchy paths.
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidVersion`] if `CARGO_PKG_VERSION` is invalid, or
    /// [`UpdateError::InstallFailed`] if Omarchy cache directories cannot be resolved.
    pub fn from_env() -> Result<Self, UpdateError> {
        let cache_dir = KovaPaths::resolve()
            .map_err(|err| UpdateError::InstallFailed {
                reason: format!("cannot resolve Omarchy updates cache directory: {err}"),
            })?
            .updates_cache_dir();
        let mut config = Self::with_cache_dir(cache_dir)?;
        if let Ok(override_url) = std::env::var(ENV_UPDATE_MANIFEST_URL) {
            let trimmed = override_url.trim();
            if !trimmed.is_empty() {
                trimmed.clone_into(&mut config.manifest_url);
            }
        }
        Ok(config)
    }

    /// Builds an [`UpdaterConfig`] pointing to an explicit `updates_cache_dir` (for tests).
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidVersion`] if `CARGO_PKG_VERSION` fails `SemVer` parsing.
    pub fn with_cache_dir(updates_cache_dir: PathBuf) -> Result<Self, UpdateError> {
        Ok(Self {
            manifest_url: DEFAULT_UPDATE_MANIFEST_URL.to_owned(),
            current_version: SemVer::parse(
                option_env!("KOVA_APP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
            )?,
            target: UpdateTarget::current(),
            updates_cache_dir,
            max_unpacked_bytes: DEFAULT_MAX_UPDATE_UNPACKED_BYTES,
            allow_insecure_http: false,
        })
    }
}

/// Metadata describing an available newer Kova release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// Currently running version.
    pub current_version: SemVer,
    /// Newer release version from `latest.json`.
    pub latest_version: SemVer,
    /// Optional RFC-3339 release timestamp from `latest.json`.
    pub release_date: Option<String>,
    /// Selected platform archive metadata and validated URL.
    pub artifact: ReleaseArtifact,
}

/// Outcome of checking `latest.json` against the running version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    /// The running version is already up-to-date (`latest <= current`).
    UpToDate {
        /// Running version.
        current: SemVer,
        /// Latest version published in `latest.json`.
        latest: SemVer,
    },
    /// A strictly newer version is available for download.
    UpdateAvailable(AvailableUpdate),
}

/// Progress updates emitted during [`Updater::download_and_install`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateProgress {
    /// Streaming archive download into the isolated cache directory.
    Downloading {
        /// Cumulative bytes downloaded so far.
        downloaded_bytes: u64,
        /// Expected total archive bytes (from `Content-Length` or manifest `size`).
        total_bytes: Option<u64>,
    },
    /// Streaming SHA-256 digest verification of the downloaded archive.
    VerifyingChecksum,
    /// Safe extraction of the verified archive into a same-filesystem staging directory.
    Extracting,
    /// Atomic swap of the `.app` bundle or Linux binary into the install destination.
    Installing,
    /// Installation succeeded; restarting Kova will launch the new version.
    ReadyToRestart,
}

/// Callback receiving [`UpdateProgress`] updates.
pub type UpdateProgressCallback = dyn Fn(UpdateProgress) + Send + Sync;

/// Headless self-updater orchestrated over an [`ArtifactTransport`].
#[derive(Debug, Clone)]
pub struct Updater<T: ArtifactTransport = ReqwestTransport> {
    config: UpdaterConfig,
    transport: T,
}

impl Updater<ReqwestTransport> {
    /// Constructs a production [`Updater`] backed by [`ReqwestTransport`] (`rustls-tls`).
    ///
    /// # Errors
    /// Returns [`UpdateError::Network`] if the underlying HTTP client cannot be constructed.
    pub fn with_reqwest(
        config: UpdaterConfig,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Self, UpdateError> {
        let ua = format!("kova-updater/{}", config.current_version);
        let transport = ReqwestTransport::with_user_agent(cancelled, &ua)
            .map_err(|err| map_toolchain_error(&config.manifest_url, err))?;
        Ok(Self::new(config, transport))
    }
}

impl<T: ArtifactTransport> Updater<T> {
    /// Constructs an [`Updater`] with a caller-provided [`ArtifactTransport`].
    #[must_use]
    pub const fn new(config: UpdaterConfig, transport: T) -> Self {
        Self { config, transport }
    }

    /// Returns the updater configuration.
    #[must_use]
    pub const fn config(&self) -> &UpdaterConfig {
        &self.config
    }

    /// Checks `latest.json` and compares the published version against `config.current_version`.
    ///
    /// # Errors
    /// Returns [`UpdateError::UnsupportedPlatform`], [`UpdateError::InvalidManifest`],
    /// [`UpdateError::InvalidVersion`], [`UpdateError::ArtifactNotFound`],
    /// [`UpdateError::Network`], or [`UpdateError::Cancelled`].
    pub async fn check_for_updates(&self) -> Result<UpdateCheckResult, UpdateError> {
        if let UpdateTarget::Unsupported { os, arch } = &self.config.target {
            return Err(UpdateError::UnsupportedPlatform {
                os: os.clone(),
                arch: arch.clone(),
            });
        }

        validate_download_url(&self.config.manifest_url, self.config.allow_insecure_http)?;
        let bytes = self
            .transport
            .fetch_json(&self.config.manifest_url)
            .await
            .map_err(|err| map_toolchain_error(&self.config.manifest_url, err))?;

        let manifest = ReleaseManifest::from_json_bytes(&bytes)?;
        if !manifest.version.is_newer_than(&self.config.current_version) {
            return Ok(UpdateCheckResult::UpToDate {
                current: self.config.current_version.clone(),
                latest: manifest.version,
            });
        }

        let artifact = manifest.select_artifact(
            &self.config.target,
            &self.config.manifest_url,
            self.config.allow_insecure_http,
        )?;

        Ok(UpdateCheckResult::UpdateAvailable(AvailableUpdate {
            current_version: self.config.current_version.clone(),
            latest_version: manifest.version,
            release_date: manifest.date,
            artifact,
        }))
    }

    /// Downloads `update.artifact`, verifies its mandatory SHA-256 digest, safely extracts it,
    /// and atomically replaces `target`.
    ///
    /// On any download failure, cancellation, or SHA-256 mismatch, deletes all temporary cache
    /// and staging files immediately without modifying `target`.
    ///
    /// # Errors
    /// Returns [`UpdateError::PermissionDenied`], [`UpdateError::Network`],
    /// [`UpdateError::ChecksumMismatch`], [`UpdateError::InstallFailed`],
    /// [`UpdateError::InvalidManifest`], or [`UpdateError::Cancelled`].
    #[allow(
        clippy::too_many_lines,
        reason = "sequential download -> verify -> extract -> atomic swap pipeline with cancellation checkpoints"
    )]
    pub async fn download_and_install(
        &self,
        update: &AvailableUpdate,
        target: &InstallTarget,
        cancelled: &AtomicBool,
        progress: Option<Arc<UpdateProgressCallback>>,
    ) -> Result<(), UpdateError> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(UpdateError::Cancelled);
        }

        validate_download_url(&update.artifact.url, self.config.allow_insecure_http)?;
        ensure_parent_writable(target)?;

        let cache_dir =
            create_isolated_cache_dir(&self.config.updates_cache_dir, &update.latest_version)?;
        let _cache_guard = CleanupDirGuard::new(cache_dir.clone());
        let archive_path = cache_dir.join(&update.artifact.name);

        let total_fallback = Some(update.artifact.size);
        let bridged = progress.as_ref().map(|cb| {
            let cb = Arc::clone(cb);
            move |ev: ProgressEvent| match ev {
                ProgressEvent::Started { total_bytes } => cb(UpdateProgress::Downloading {
                    downloaded_bytes: 0,
                    total_bytes: total_bytes.or(total_fallback),
                }),
                ProgressEvent::Chunk {
                    downloaded_bytes,
                    total_bytes,
                } => cb(UpdateProgress::Downloading {
                    downloaded_bytes,
                    total_bytes: total_bytes.or(total_fallback),
                }),
                ProgressEvent::VerifyingChecksum
                | ProgressEvent::Extracting
                | ProgressEvent::Completed => {}
            }
        });
        let cb_ref: Option<&ProgressCallback> = match bridged.as_ref() {
            Some(b) => Some(b),
            None => None,
        };

        self.transport
            .download_to_path(&update.artifact.url, &archive_path, cb_ref)
            .await
            .map_err(|err| map_toolchain_error(&update.artifact.url, err))?;

        if cancelled.load(Ordering::Relaxed) {
            return Err(UpdateError::Cancelled);
        }

        let meta = fs::metadata(&archive_path).map_err(|err| UpdateError::InstallFailed {
            reason: format!(
                "downloaded archive `{}` is unreadable: {err}",
                archive_path.display()
            ),
        })?;
        if meta.len() == 0 || meta.len() > MAX_UPDATE_ARCHIVE_BYTES {
            return Err(UpdateError::InvalidManifest {
                reason: format!(
                    "downloaded archive size {} exceeds allowed bounds (1..={MAX_UPDATE_ARCHIVE_BYTES})",
                    meta.len()
                ),
            });
        }

        if let Some(ref cb) = progress {
            cb(UpdateProgress::VerifyingChecksum);
        }

        let verify_path = archive_path.clone();
        let expected_sha = update.artifact.sha256.clone();
        let artifact_name = update.artifact.name.clone();
        tokio::task::spawn_blocking(move || verify_sha256_file(&verify_path, &expected_sha))
            .await
            .map_err(|err| UpdateError::InstallFailed {
                reason: format!("checksum verification task failed: {err}"),
            })?
            .map_err(|err| match err {
                ToolchainError::ChecksumMismatch {
                    expected, actual, ..
                } => UpdateError::ChecksumMismatch {
                    artifact: artifact_name,
                    expected,
                    actual,
                },
                other => UpdateError::InstallFailed {
                    reason: other.to_string(),
                },
            })?;

        if cancelled.load(Ordering::Relaxed) {
            return Err(UpdateError::Cancelled);
        }

        if let Some(ref cb) = progress {
            cb(UpdateProgress::Extracting);
        }

        let format = update.artifact.format;
        let version = update.latest_version.clone();
        let target_clone = target.clone();
        let max_unpacked = self.config.max_unpacked_bytes;
        let staged = tokio::task::spawn_blocking(move || {
            stage_from_archive(&archive_path, format, &version, &target_clone, max_unpacked)
        })
        .await
        .map_err(|err| UpdateError::InstallFailed {
            reason: format!("archive extraction task failed: {err}"),
        })??;

        if cancelled.load(Ordering::Relaxed) {
            drop(staged);
            return Err(UpdateError::Cancelled);
        }

        if let Some(ref cb) = progress {
            cb(UpdateProgress::Installing);
        }

        tokio::task::spawn_blocking(move || staged.commit())
            .await
            .map_err(|err| UpdateError::InstallFailed {
                reason: format!("install swap task failed: {err}"),
            })??;

        if let Some(ref cb) = progress {
            cb(UpdateProgress::ReadyToRestart);
        }

        Ok(())
    }
}

fn create_isolated_cache_dir(
    updates_cache_dir: &std::path::Path,
    version: &SemVer,
) -> Result<PathBuf, UpdateError> {
    fs::create_dir_all(updates_cache_dir).map_err(|err| UpdateError::InstallFailed {
        reason: format!(
            "cannot create updates cache directory `{}`: {err}",
            updates_cache_dir.display()
        ),
    })?;
    let seq = CACHE_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = updates_cache_dir.join(format!("{version}-{}-{seq}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|err| UpdateError::InstallFailed {
        reason: format!(
            "cannot create update staging cache `{}`: {err}",
            dir.display()
        ),
    })?;
    Ok(dir)
}

fn map_toolchain_error(url: &str, err: ToolchainError) -> UpdateError {
    match err {
        ToolchainError::Cancelled => UpdateError::Cancelled,
        ToolchainError::DownloadFailed { url: u, reason } => UpdateError::Network {
            url: if u.is_empty() { url.to_owned() } else { u },
            reason,
        },
        ToolchainError::ChecksumMismatch {
            artifact,
            expected,
            actual,
        } => UpdateError::ChecksumMismatch {
            artifact,
            expected,
            actual,
        },
        other => UpdateError::InstallFailed {
            reason: other.to_string(),
        },
    }
}
