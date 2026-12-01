//! Cloudflare R2 release manifest parsing, validation, and platform artifact selection (`KOVA-072`).

use std::fmt;

use serde::Deserialize;

use super::UpdateError;
use super::semver::SemVer;
use crate::download::ArchiveFormat;

/// Default public Cloudflare R2 bucket base URL for Kova releases.
pub const DEFAULT_UPDATE_BASE_URL: &str = "https://pub-96651a051b634ae7bf44a3d953424aa0.r2.dev";

/// Default Cloudflare R2 manifest URL (`latest.json`).
pub const DEFAULT_UPDATE_MANIFEST_URL: &str =
    "https://pub-96651a051b634ae7bf44a3d953424aa0.r2.dev/releases/latest/latest.json";

/// Hard upper bound on a downloaded release archive (`512 MiB`).
pub const MAX_UPDATE_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum unpacked byte budget when extracting a release archive (`512 MiB`).
pub const DEFAULT_MAX_UPDATE_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

/// Target platform and architecture supported by Kova's R2 distribution pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateTarget {
    /// macOS Apple Silicon (`aarch64-apple-darwin`) packaged as `.zip`.
    MacOsArm64,
    /// Linux `x86_64` (`x86_64-unknown-linux-gnu`) packaged as `.tar.gz`.
    LinuxX86_64,
    /// Any other OS/architecture combination without published self-update artifacts.
    Unsupported {
        /// Operating system identifier (`std::env::consts::OS`).
        os: String,
        /// CPU architecture identifier (`std::env::consts::ARCH`).
        arch: String,
    },
}

impl UpdateTarget {
    /// Detects the host platform at compile time.
    #[must_use]
    pub fn current() -> Self {
        Self::from_os_arch(std::env::consts::OS, std::env::consts::ARCH)
    }

    /// Maps an `(os, arch)` pair (matching `std::env::consts`) onto an [`UpdateTarget`].
    #[must_use]
    pub fn from_os_arch(os: &str, arch: &str) -> Self {
        match (os, arch) {
            ("macos", "aarch64") => Self::MacOsArm64,
            ("linux", "x86_64") => Self::LinuxX86_64,
            _ => Self::Unsupported {
                os: os.to_owned(),
                arch: arch.to_owned(),
            },
        }
    }

    /// Archive container format expected for this target, if supported.
    #[must_use]
    pub const fn archive_format(&self) -> Option<ArchiveFormat> {
        match self {
            Self::MacOsArm64 => Some(ArchiveFormat::Zip),
            Self::LinuxX86_64 => Some(ArchiveFormat::TarGz),
            Self::Unsupported { .. } => None,
        }
    }
}

impl fmt::Display for UpdateTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MacOsArm64 => f.write_str("macos-arm64"),
            Self::LinuxX86_64 => f.write_str("linux-x86_64"),
            Self::Unsupported { os, arch } => write!(f, "{os}-{arch}"),
        }
    }
}

/// Validated release artifact entry from `latest.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseFileEntry {
    /// Safe filename without path separators or traversal components.
    pub name: String,
    /// Declared archive byte size (`1..=MAX_UPDATE_ARCHIVE_BYTES`).
    pub size: u64,
    /// Lowercase 64-hex-digit SHA-256 digest.
    pub sha256: String,
    /// Optional explicit download URL.
    pub url: Option<String>,
}

/// Parsed and validated `latest.json` release manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseManifest {
    /// Release version parsed as `SemVer` 2.0.0.
    pub version: SemVer,
    /// Optional RFC-3339 release timestamp string.
    pub date: Option<String>,
    /// Non-empty list of validated release artifact entries.
    pub files: Vec<ReleaseFileEntry>,
    /// Optional URL to `SHA256SUMS.txt`.
    pub sha256sums_url: Option<String>,
}

/// Platform-matched downloadable archive selected from a [`ReleaseManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseArtifact {
    /// Archive filename.
    pub name: String,
    /// Declared archive size in bytes.
    pub size: u64,
    /// Mandatory lowercase 64-hex-digit SHA-256 digest.
    pub sha256: String,
    /// Validated download URL (`https://` unless insecure HTTP was explicitly enabled for tests).
    pub url: String,
    /// Expected archive format.
    pub format: ArchiveFormat,
}

#[derive(Deserialize)]
struct RawReleaseManifest {
    version: String,
    #[serde(default)]
    date: Option<String>,
    files: Vec<RawReleaseFileEntry>,
    #[serde(default)]
    sha256sums_url: Option<String>,
}

#[derive(Deserialize)]
struct RawReleaseFileEntry {
    name: String,
    size: u64,
    sha256: String,
    #[serde(default)]
    url: Option<String>,
}

impl ReleaseManifest {
    /// Parses and validates raw JSON bytes of `latest.json`.
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidManifest`] if the JSON is malformed, `files` is empty,
    /// any filename contains path separators or traversal segments, any `sha256` is not
    /// strictly 64 hexadecimal characters, or any `size` is zero / exceeds
    /// [`MAX_UPDATE_ARCHIVE_BYTES`]. Returns [`UpdateError::InvalidVersion`] if `version`
    /// is not valid `SemVer` 2.0.0.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, UpdateError> {
        let raw: RawReleaseManifest =
            serde_json::from_slice(bytes).map_err(|err| UpdateError::InvalidManifest {
                reason: format!("invalid JSON manifest: {err}"),
            })?;

        let version = SemVer::parse(&raw.version)?;
        if raw.files.is_empty() {
            return Err(UpdateError::InvalidManifest {
                reason: "manifest `files` array must not be empty".to_owned(),
            });
        }

        let mut files = Vec::with_capacity(raw.files.len());
        for entry in raw.files {
            validate_safe_filename(&entry.name)?;
            if entry.size == 0 || entry.size > MAX_UPDATE_ARCHIVE_BYTES {
                return Err(UpdateError::InvalidManifest {
                    reason: format!(
                        "invalid size {} for `{}` (expected 1..={MAX_UPDATE_ARCHIVE_BYTES})",
                        entry.size, entry.name
                    ),
                });
            }
            let sha256 = validate_sha256_hex(&entry.sha256, &entry.name)?;
            let url = entry
                .url
                .map(|u| u.trim().to_owned())
                .filter(|u| !u.is_empty());

            files.push(ReleaseFileEntry {
                name: entry.name,
                size: entry.size,
                sha256,
                url,
            });
        }

        Ok(Self {
            version,
            date: raw
                .date
                .map(|d| d.trim().to_owned())
                .filter(|d| !d.is_empty()),
            files,
            sha256sums_url: raw
                .sha256sums_url
                .map(|u| u.trim().to_owned())
                .filter(|u| !u.is_empty()),
        })
    }

    /// Selects the artifact matching `target` and validates its download URL.
    ///
    /// # Errors
    /// Returns [`UpdateError::UnsupportedPlatform`] for unsupported OS/architecture pairs,
    /// [`UpdateError::ArtifactNotFound`] if no matching archive exists in `files`, or
    /// [`UpdateError::InvalidManifest`] if the resolved download URL violates HTTPS policy.
    pub fn select_artifact(
        &self,
        target: &UpdateTarget,
        manifest_url: &str,
        allow_insecure_http: bool,
    ) -> Result<ReleaseArtifact, UpdateError> {
        let (suffix, preferred, format) = match target {
            UpdateTarget::MacOsArm64 => (
                "-macos-arm64.zip",
                format!("kova-{}-macos-arm64.zip", self.version),
                ArchiveFormat::Zip,
            ),
            UpdateTarget::LinuxX86_64 => (
                "-linux-x86_64.tar.gz",
                format!("kova-{}-linux-x86_64.tar.gz", self.version),
                ArchiveFormat::TarGz,
            ),
            UpdateTarget::Unsupported { os, arch } => {
                return Err(UpdateError::UnsupportedPlatform {
                    os: os.clone(),
                    arch: arch.clone(),
                });
            }
        };

        let entry = self
            .files
            .iter()
            .find(|f| f.name == preferred)
            .or_else(|| self.files.iter().find(|f| f.name.ends_with(suffix)))
            .ok_or_else(|| UpdateError::ArtifactNotFound {
                version: self.version.to_string(),
                target: target.to_string(),
            })?;

        let url = match &entry.url {
            Some(explicit) => explicit.clone(),
            None => derive_artifact_url(manifest_url, &self.version, &entry.name),
        };
        validate_download_url(&url, allow_insecure_http)?;

        Ok(ReleaseArtifact {
            name: entry.name.clone(),
            size: entry.size,
            sha256: entry.sha256.clone(),
            url,
            format,
        })
    }
}

/// Validates a manifest or artifact download URL against Kova's HTTPS policy.
///
/// # Errors
/// Returns [`UpdateError::InvalidManifest`] if the URL has whitespace/control chars or does
/// not start with `https://` (unless `allow_insecure_http` is `true` and it starts with
/// `http://`).
pub(super) fn validate_download_url(
    url: &str,
    allow_insecure_http: bool,
) -> Result<(), UpdateError> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(UpdateError::InvalidManifest {
            reason: format!("invalid URL `{url}`"),
        });
    }
    let has_valid_scheme = if allow_insecure_http {
        trimmed.starts_with("https://") || trimmed.starts_with("http://")
    } else {
        trimmed.starts_with("https://")
    };
    if !has_valid_scheme {
        return Err(UpdateError::InvalidManifest {
            reason: format!("non-HTTPS URL rejected: `{trimmed}`"),
        });
    }
    let after_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    let host = after_scheme.split('/').next().unwrap_or("");
    if host.is_empty() {
        return Err(UpdateError::InvalidManifest {
            reason: format!("URL missing host: `{trimmed}`"),
        });
    }
    Ok(())
}

fn derive_artifact_url(manifest_url: &str, version: &SemVer, file_name: &str) -> String {
    let without_query = manifest_url
        .split(['?', '#'])
        .next()
        .unwrap_or(manifest_url)
        .trim_end_matches('/');

    if let Some(base) = without_query.strip_suffix("/releases/latest/latest.json") {
        return format!("{base}/releases/{version}/{file_name}");
    }
    if let Some(base) = without_query.strip_suffix("/latest.json") {
        return format!("{base}/releases/{version}/{file_name}");
    }
    if let Some((parent, _)) = without_query.rsplit_once('/') {
        return format!("{parent}/releases/{version}/{file_name}");
    }
    format!("{without_query}/releases/{version}/{file_name}")
}

fn validate_safe_filename(name: &str) -> Result<(), UpdateError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0'])
        || name.contains("..")
    {
        return Err(UpdateError::InvalidManifest {
            reason: format!("unsafe artifact filename `{name}`"),
        });
    }
    Ok(())
}

fn validate_sha256_hex(raw: &str, artifact_name: &str) -> Result<String, UpdateError> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UpdateError::InvalidManifest {
            reason: format!(
                "invalid SHA-256 digest for `{artifact_name}` (expected 64 hex characters)"
            ),
        });
    }
    Ok(normalized)
}
