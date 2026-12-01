//! Headless integration tests for `kova_toolchain::updater` (`KOVA-072`).
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration test harness aborts immediately with context"
)]

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use flate2::Compression;
use flate2::write::GzEncoder;
use kova_toolchain::download::{ArchiveFormat, ArtifactTransport, ProgressCallback, ProgressEvent};
use kova_toolchain::updater::{
    AvailableUpdate, InstallTarget, MAX_UPDATE_ARCHIVE_BYTES, ReleaseManifest, SemVer,
    UpdateCheckResult, UpdateError, UpdateProgress, UpdateTarget, Updater, UpdaterConfig,
    build_relaunch_command, resolve_macos_install_target, swap_macos_bundle_with,
};
use kova_toolchain::{ToolchainError, extract_archive_safe};
use sha2::{Digest, Sha256};
use tar::Builder as TarBuilder;
use tempfile::TempDir;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

#[derive(Clone, Default)]
struct MockTransport {
    json_payloads: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    binary_payloads: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    omit_content_length: bool,
    cancel_after_first_chunk: Option<Arc<AtomicBool>>,
    cancelled: Option<Arc<AtomicBool>>,
}

impl MockTransport {
    fn with_json(url: &str, json: &[u8]) -> Self {
        let transport = Self::default();
        transport
            .json_payloads
            .lock()
            .expect("lock")
            .insert(url.to_owned(), json.to_vec());
        transport
    }

    fn insert_artifact(&self, url: &str, bytes: Vec<u8>) {
        self.binary_payloads
            .lock()
            .expect("lock")
            .insert(url.to_owned(), bytes);
    }
}

impl ArtifactTransport for MockTransport {
    fn fetch_json<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ToolchainError>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(flag) = &self.cancelled
                && flag.load(AtomicOrdering::Relaxed)
            {
                return Err(ToolchainError::Cancelled);
            }
            self.json_payloads
                .lock()
                .expect("lock")
                .get(url)
                .cloned()
                .ok_or_else(|| ToolchainError::DownloadFailed {
                    url: url.to_owned(),
                    reason: "404 Not Found".to_owned(),
                })
        })
    }

    fn download_to_path<'a>(
        &'a self,
        url: &'a str,
        dest: &'a Path,
        progress: Option<&'a ProgressCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ToolchainError>> + Send + 'a>> {
        Box::pin(async move {
            let bytes = self
                .binary_payloads
                .lock()
                .expect("lock")
                .get(url)
                .cloned()
                .ok_or_else(|| ToolchainError::DownloadFailed {
                    url: url.to_owned(),
                    reason: "404 Not Found".to_owned(),
                })?;

            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| ToolchainError::io(parent.display().to_string(), &err))?;
            }

            let total_bytes = if self.omit_content_length {
                None
            } else {
                Some(bytes.len() as u64)
            };
            if let Some(cb) = progress {
                cb(ProgressEvent::Started { total_bytes });
            }

            let part_path = dest.with_extension("part");
            let mut part = File::create(&part_path)
                .map_err(|err| ToolchainError::io(part_path.display().to_string(), &err))?;

            let midpoint = (bytes.len() / 2).max(1).min(bytes.len());
            for (idx, chunk) in bytes.chunks(midpoint).enumerate() {
                if let Some(flag) = &self.cancelled
                    && flag.load(AtomicOrdering::Relaxed)
                {
                    return Err(ToolchainError::Cancelled);
                }
                part.write_all(chunk)
                    .map_err(|err| ToolchainError::io(part_path.display().to_string(), &err))?;
                if let Some(cb) = progress {
                    let downloaded = if idx == 0 {
                        chunk.len() as u64
                    } else {
                        bytes.len() as u64
                    };
                    cb(ProgressEvent::Chunk {
                        downloaded_bytes: downloaded,
                        total_bytes,
                    });
                }
                if idx == 0
                    && let Some(flag) = &self.cancel_after_first_chunk
                {
                    flag.store(true, AtomicOrdering::Relaxed);
                }
            }

            if let Some(flag) = &self.cancelled
                && flag.load(AtomicOrdering::Relaxed)
            {
                return Err(ToolchainError::Cancelled);
            }

            part.sync_all()
                .map_err(|err| ToolchainError::io(part_path.display().to_string(), &err))?;
            drop(part);
            fs::rename(&part_path, dest)
                .map_err(|err| ToolchainError::io(dest.display().to_string(), &err))?;
            Ok(())
        })
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn build_zip_bytes(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let cursor = io::Cursor::new(Vec::new());
    let mut zip = ZipWriter::new(cursor);
    for (name, data, mode) in entries {
        let options = SimpleFileOptions::default().unix_permissions(*mode);
        zip.start_file(*name, options).expect("start zip entry");
        zip.write_all(data).expect("write zip entry");
    }
    zip.finish().expect("finish zip").into_inner()
}

fn build_tar_gz_bytes(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut tar = TarBuilder::new(encoder);
    for (name, data, mode) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(*mode);
        header.set_cksum();
        tar.append_data(&mut header, *name, *data)
            .expect("append tar entry");
    }
    let encoder = tar.into_inner().expect("finish tar");
    encoder.finish().expect("finish gzip")
}

fn build_zip_with_traversal() -> Vec<u8> {
    build_zip_bytes(&[("../evil.txt", b"pwned", 0o644)])
}

fn build_tar_gz_with_traversal() -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut tar = TarBuilder::new(encoder);
    let mut header = tar::Header::new_gnu();
    let payload = b"pwned";
    header.set_size(payload.len() as u64);
    header.set_mode(0o644);
    // Write raw header with `..` traversal directly into path bytes + checksum.
    let raw_bytes = header.as_mut_bytes();
    let path_bytes = b"../evil.txt";
    raw_bytes[..path_bytes.len()].copy_from_slice(path_bytes);
    header.set_cksum();
    tar.append(&header, &payload[..]).expect("append raw");
    tar.into_inner().expect("tar").finish().expect("gzip")
}

fn write_mock_macos_bundle(bundle_dir: &Path, binary_contents: &[u8], plist_contents: &[u8]) {
    let macos_dir = bundle_dir.join("Contents").join("MacOS");
    fs::create_dir_all(&macos_dir).expect("create MacOS dir");
    let bin_path = macos_dir.join("kova");
    fs::write(&bin_path, binary_contents).expect("write kova bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    fs::write(
        bundle_dir.join("Contents").join("Info.plist"),
        plist_contents,
    )
    .expect("write plist");
}

#[test]
fn semver_ordering_and_validation_match_spec() {
    let ordered = [
        "0.1.0",
        "v0.1.1",
        "0.2.0-alpha.1",
        "0.2.0-alpha.beta",
        "0.2.0-rc.1",
        "0.2.0",
        "1.0.0",
    ]
    .map(|raw| SemVer::parse(raw).expect("valid semver"));

    for pair in ordered.windows(2) {
        assert_eq!(
            pair[0].cmp_precedence(&pair[1]),
            Ordering::Less,
            "expected {} < {}",
            pair[0],
            pair[1]
        );
        assert!(pair[1].is_newer_than(&pair[0]));
        assert!(!pair[0].is_newer_than(&pair[1]));
    }

    let plain = SemVer::parse("0.2.0").expect("plain");
    let with_build = SemVer::parse("v0.2.0+build.42").expect("build");
    assert_eq!(plain.cmp_precedence(&with_build), Ordering::Equal);
    assert_eq!(with_build.build(), Some("build.42"));
    assert_eq!(with_build.to_string(), "0.2.0+build.42");
    assert!(!with_build.is_newer_than(&plain));

    for invalid in [
        "",
        "01.0.0",
        "0.01.0",
        "1.2",
        "1.2.3.4",
        "1.2.3-",
        "1.2.3+",
        "1.2.3-01",
        "1.2.3-alpha..1",
        "-1.0.0",
    ] {
        assert!(
            matches!(
                SemVer::parse(invalid),
                Err(UpdateError::InvalidVersion { .. })
            ),
            "expected `{invalid}` to be rejected"
        );
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "single table-driven contract test for R2 manifest schema and rejection cases"
)]
fn manifest_validation_and_platform_selection_cover_r2_contract() {
    let sha = "A".repeat(64);
    let json = serde_json::json!({
        "version": "v0.2.0",
        "date": "2026-12-01T12:00:00Z",
        "files": [
            {
                "name": "kova-0.2.0-macos-arm64.dmg",
                "size": 41_000_000_u64,
                "sha256": sha,
                "url": "https://pub-96651a051b634ae7bf44a3d953424aa0.r2.dev/releases/0.2.0/kova-0.2.0-macos-arm64.dmg"
            },
            {
                "name": "kova-0.2.0-macos-arm64.zip",
                "size": 44_351_234_u64,
                "sha256": sha
            },
            {
                "name": "kova-0.2.0-linux-x86_64.tar.gz",
                "size": 38_900_000_u64,
                "sha256": sha,
                "url": "https://pub-96651a051b634ae7bf44a3d953424aa0.r2.dev/releases/0.2.0/kova-0.2.0-linux-x86_64.tar.gz"
            }
        ],
        "sha256sums_url": "https://pub-96651a051b634ae7bf44a3d953424aa0.r2.dev/releases/0.2.0/SHA256SUMS.txt"
    })
    .to_string();

    let manifest = ReleaseManifest::from_json_bytes(json.as_bytes()).expect("valid manifest");
    assert_eq!(manifest.version.to_string(), "0.2.0");

    let manifest_url =
        "https://pub-96651a051b634ae7bf44a3d953424aa0.r2.dev/releases/latest/latest.json";

    // macOS arm64 must select .zip (never .dmg) and derive fallback URL when omitted.
    let mac = manifest
        .select_artifact(&UpdateTarget::MacOsArm64, manifest_url, false)
        .expect("mac artifact");
    assert_eq!(mac.name, "kova-0.2.0-macos-arm64.zip");
    assert_eq!(mac.format, ArchiveFormat::Zip);
    assert_eq!(mac.sha256, "a".repeat(64));
    assert_eq!(
        mac.url,
        "https://pub-96651a051b634ae7bf44a3d953424aa0.r2.dev/releases/0.2.0/kova-0.2.0-macos-arm64.zip"
    );

    // Linux x86_64 selects .tar.gz with explicit URL.
    let linux = manifest
        .select_artifact(&UpdateTarget::LinuxX86_64, manifest_url, false)
        .expect("linux artifact");
    assert_eq!(linux.name, "kova-0.2.0-linux-x86_64.tar.gz");
    assert_eq!(linux.format, ArchiveFormat::TarGz);

    // Unsupported architectures return UnsupportedPlatform.
    for (os, arch) in [
        ("macos", "x86_64"),
        ("linux", "aarch64"),
        ("windows", "x86_64"),
    ] {
        let err = manifest
            .select_artifact(&UpdateTarget::from_os_arch(os, arch), manifest_url, false)
            .expect_err("unsupported");
        assert!(matches!(err, UpdateError::UnsupportedPlatform { .. }));
    }

    // Non-HTTPS URL rejected unless allow_insecure_http is set.
    let http_json = serde_json::json!({
        "version": "0.2.0",
        "files": [{
            "name": "kova-0.2.0-linux-x86_64.tar.gz",
            "size": 1024,
            "sha256": sha,
            "url": "http://insecure.example.com/kova.tar.gz"
        }]
    })
    .to_string();
    let http_manifest = ReleaseManifest::from_json_bytes(http_json.as_bytes()).expect("parses");
    assert!(matches!(
        http_manifest.select_artifact(&UpdateTarget::LinuxX86_64, manifest_url, false),
        Err(UpdateError::InvalidManifest { .. })
    ));
    assert!(
        http_manifest
            .select_artifact(&UpdateTarget::LinuxX86_64, manifest_url, true)
            .is_ok()
    );

    // Missing artifact returns ArtifactNotFound.
    let mac_only = serde_json::json!({
        "version": "0.2.0",
        "files": [{
            "name": "kova-0.2.0-macos-arm64.zip",
            "size": 1024,
            "sha256": sha
        }]
    })
    .to_string();
    let mac_only_manifest = ReleaseManifest::from_json_bytes(mac_only.as_bytes()).expect("parses");
    assert!(matches!(
        mac_only_manifest.select_artifact(&UpdateTarget::LinuxX86_64, manifest_url, false),
        Err(UpdateError::ArtifactNotFound { .. })
    ));

    // Malformed SHA-256, traversal filenames, and invalid sizes are rejected.
    for bad in [
        serde_json::json!({"version": "0.2.0", "files": []}),
        serde_json::json!({"version": "0.2.0", "files": [{"name": "kova.zip", "size": 100, "sha256": "deadbeef"}]}),
        serde_json::json!({"version": "0.2.0", "files": [{"name": "../kova.zip", "size": 100, "sha256": sha}]}),
        serde_json::json!({"version": "0.2.0", "files": [{"name": "dir/kova.zip", "size": 100, "sha256": sha}]}),
        serde_json::json!({"version": "0.2.0", "files": [{"name": "kova.zip", "size": 0, "sha256": sha}]}),
        serde_json::json!({"version": "0.2.0", "files": [{"name": "kova.zip", "size": MAX_UPDATE_ARCHIVE_BYTES + 1, "sha256": sha}]}),
    ] {
        let bytes = bad.to_string().into_bytes();
        assert!(
            matches!(
                ReleaseManifest::from_json_bytes(&bytes),
                Err(UpdateError::InvalidManifest { .. })
            ),
            "expected InvalidManifest for {bad}"
        );
    }
}

#[tokio::test]
async fn macos_end_to_end_download_verify_and_atomic_swap() {
    let temp = TempDir::new().expect("tempdir");
    let cache_dir = temp.path().join("cache/updates");
    let apps_dir = temp.path().join("Applications");
    let bundle_dir = apps_dir.join("Kova.app");
    write_mock_macos_bundle(&bundle_dir, b"old-binary-v0.1.0", b"<plist>0.1.0</plist>");

    let zip_bytes = build_zip_bytes(&[
        ("__MACOSX/._Kova.app", b"appledouble", 0o644),
        ("Kova.app/Contents/MacOS/kova", b"new-binary-v0.2.0", 0o755),
        (
            "Kova.app/Contents/Info.plist",
            b"<plist>0.2.0</plist>",
            0o644,
        ),
    ]);
    let zip_sha = sha256_hex(&zip_bytes);

    let manifest_url = "https://updates.example.com/releases/latest/latest.json";
    let zip_url = "https://updates.example.com/releases/0.2.0/kova-0.2.0-macos-arm64.zip";
    let manifest_json = serde_json::json!({
        "version": "0.2.0",
        "date": "2026-12-01T12:00:00Z",
        "files": [
            {
                "name": "kova-0.2.0-macos-arm64.dmg",
                "size": 999,
                "sha256": "0".repeat(64)
            },
            {
                "name": "kova-0.2.0-macos-arm64.zip",
                "size": zip_bytes.len() as u64,
                "sha256": zip_sha
            }
        ]
    })
    .to_string();

    let mut transport = MockTransport::with_json(manifest_url, manifest_json.as_bytes());
    transport.omit_content_length = true;
    transport.insert_artifact(zip_url, zip_bytes.clone());

    let mut config = UpdaterConfig::with_cache_dir(cache_dir.clone()).expect("config");
    config.manifest_url = manifest_url.to_owned();
    config.current_version = SemVer::parse("0.1.0").expect("v0.1.0");
    config.target = UpdateTarget::MacOsArm64;

    let updater = Updater::new(config, transport);
    let check = updater.check_for_updates().await.expect("check");
    let UpdateCheckResult::UpdateAvailable(available) = check else {
        panic!("expected UpdateAvailable, got {check:?}");
    };
    assert_eq!(available.artifact.name, "kova-0.2.0-macos-arm64.zip");

    let events = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);
    let cb: Arc<kova_toolchain::updater::UpdateProgressCallback> =
        Arc::new(move |progress: UpdateProgress| {
            events_cb.lock().expect("lock").push(progress);
        });

    let cancelled = AtomicBool::new(false);
    let install_target = InstallTarget::MacOsAppBundle(bundle_dir.clone());
    updater
        .download_and_install(&available, &install_target, &cancelled, Some(cb))
        .await
        .expect("install");

    // Verify new bundle is in place with 0o755 executable permissions.
    assert_eq!(
        fs::read(bundle_dir.join("Contents/MacOS/kova")).expect("read new bin"),
        b"new-binary-v0.2.0"
    );
    assert_eq!(
        fs::read(bundle_dir.join("Contents/Info.plist")).expect("read new plist"),
        b"<plist>0.2.0</plist>"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(bundle_dir.join("Contents/MacOS/kova"))
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
    }

    // Backup, staging, __MACOSX, and download cache directories are cleaned up.
    let app_entries: Vec<String> = fs::read_dir(&apps_dir)
        .expect("read apps dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(app_entries, vec!["Kova.app"]);
    assert_eq!(fs::read_dir(&cache_dir).expect("read cache").count(), 0);

    let recorded = events.lock().expect("lock");
    assert!(recorded.iter().any(|e| matches!(
        e,
        UpdateProgress::Downloading {
            total_bytes: Some(total),
            ..
        } if *total == zip_bytes.len() as u64
    )));
    assert!(recorded.contains(&UpdateProgress::VerifyingChecksum));
    assert!(recorded.contains(&UpdateProgress::Extracting));
    assert!(recorded.contains(&UpdateProgress::Installing));
    assert_eq!(recorded.last(), Some(&UpdateProgress::ReadyToRestart));
}

#[tokio::test]
async fn linux_end_to_end_download_verify_and_atomic_swap() {
    let temp = TempDir::new().expect("tempdir");
    let cache_dir = temp.path().join("cache/updates");
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).expect("bin dir");
    let target_bin = bin_dir.join("kova");
    fs::write(&target_bin, b"old-linux-bin-0.1.0").expect("write old bin");

    let tar_bytes = build_tar_gz_bytes(&[(
        "kova-0.2.0-linux-x86_64/kova",
        b"new-linux-bin-0.2.0",
        0o755,
    )]);
    let tar_sha = sha256_hex(&tar_bytes);

    let manifest_url = "https://updates.example.com/releases/latest/latest.json";
    let tar_url = "https://updates.example.com/releases/0.2.0/kova-0.2.0-linux-x86_64.tar.gz";
    let manifest_json = serde_json::json!({
        "version": "0.2.0",
        "files": [{
            "name": "kova-0.2.0-linux-x86_64.tar.gz",
            "size": tar_bytes.len() as u64,
            "sha256": tar_sha
        }]
    })
    .to_string();

    let transport = MockTransport::with_json(manifest_url, manifest_json.as_bytes());
    transport.insert_artifact(tar_url, tar_bytes);

    let mut config = UpdaterConfig::with_cache_dir(cache_dir.clone()).expect("config");
    config.manifest_url = manifest_url.to_owned();
    config.current_version = SemVer::parse("0.1.0").expect("v0.1.0");
    config.target = UpdateTarget::LinuxX86_64;

    let updater = Updater::new(config, transport);
    let UpdateCheckResult::UpdateAvailable(available) =
        updater.check_for_updates().await.expect("check")
    else {
        panic!("expected UpdateAvailable");
    };

    let cancelled = AtomicBool::new(false);
    let install_target = InstallTarget::LinuxBinary(target_bin.clone());
    updater
        .download_and_install(&available, &install_target, &cancelled, None)
        .await
        .expect("linux install");

    assert_eq!(fs::read(&target_bin).expect("read"), b"new-linux-bin-0.2.0");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&target_bin)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
    }

    let entries: Vec<String> = fs::read_dir(&bin_dir)
        .expect("read bin dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["kova"]);
    assert_eq!(fs::read_dir(&cache_dir).expect("read cache").count(), 0);
}

#[tokio::test]
async fn sha256_mismatch_aborts_deletes_cache_and_leaves_target_untouched() {
    let temp = TempDir::new().expect("tempdir");
    let cache_dir = temp.path().join("cache/updates");
    let bundle_dir = temp.path().join("Applications/Kova.app");
    write_mock_macos_bundle(&bundle_dir, b"original-v0.1.0", b"<plist>0.1.0</plist>");

    let real_zip = build_zip_bytes(&[
        ("Kova.app/Contents/MacOS/kova", b"tampered", 0o755),
        (
            "Kova.app/Contents/Info.plist",
            b"<plist>0.2.0</plist>",
            0o644,
        ),
    ]);
    let expected_sha = sha256_hex(b"completely-different-archive-bytes");

    let manifest_url = "https://updates.example.com/releases/latest/latest.json";
    let zip_url = "https://updates.example.com/releases/0.2.0/kova-0.2.0-macos-arm64.zip";
    let manifest_json = serde_json::json!({
        "version": "0.2.0",
        "files": [{
            "name": "kova-0.2.0-macos-arm64.zip",
            "size": real_zip.len() as u64,
            "sha256": expected_sha
        }]
    })
    .to_string();

    let transport = MockTransport::with_json(manifest_url, manifest_json.as_bytes());
    transport.insert_artifact(zip_url, real_zip);

    let mut config = UpdaterConfig::with_cache_dir(cache_dir.clone()).expect("config");
    config.manifest_url = manifest_url.to_owned();
    config.current_version = SemVer::parse("0.1.0").expect("v0.1.0");
    config.target = UpdateTarget::MacOsArm64;

    let updater = Updater::new(config, transport);
    let UpdateCheckResult::UpdateAvailable(available) =
        updater.check_for_updates().await.expect("check")
    else {
        panic!("expected UpdateAvailable");
    };

    let cancelled = AtomicBool::new(false);
    let err = updater
        .download_and_install(
            &available,
            &InstallTarget::MacOsAppBundle(bundle_dir.clone()),
            &cancelled,
            None,
        )
        .await
        .expect_err("checksum mismatch must fail");

    assert!(matches!(err, UpdateError::ChecksumMismatch { .. }));
    assert_eq!(
        fs::read(bundle_dir.join("Contents/MacOS/kova")).expect("original bin intact"),
        b"original-v0.1.0"
    );
    assert_eq!(fs::read_dir(&cache_dir).expect("cache cleaned").count(), 0);
}

#[tokio::test]
async fn cancellation_mid_download_cleans_part_and_cache() {
    let temp = TempDir::new().expect("tempdir");
    let cache_dir = temp.path().join("cache/updates");
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).expect("bin dir");
    let target_bin = bin_dir.join("kova");
    fs::write(&target_bin, b"original-bin").expect("write");

    let payload = vec![b'x'; 4096];
    let sha = sha256_hex(&payload);
    let url = "https://updates.example.com/releases/0.2.0/kova-0.2.0-linux-x86_64.tar.gz";

    let cancelled = Arc::new(AtomicBool::new(false));
    let transport = MockTransport {
        cancelled: Some(Arc::clone(&cancelled)),
        cancel_after_first_chunk: Some(Arc::clone(&cancelled)),
        ..Default::default()
    };
    transport.insert_artifact(url, payload.clone());

    let mut config = UpdaterConfig::with_cache_dir(cache_dir.clone()).expect("config");
    config.target = UpdateTarget::LinuxX86_64;
    let updater = Updater::new(config, transport);

    let update = AvailableUpdate {
        current_version: SemVer::parse("0.1.0").expect("v0.1.0"),
        latest_version: SemVer::parse("0.2.0").expect("v0.2.0"),
        release_date: None,
        artifact: kova_toolchain::updater::ReleaseArtifact {
            name: "kova-0.2.0-linux-x86_64.tar.gz".to_owned(),
            size: payload.len() as u64,
            sha256: sha,
            url: url.to_owned(),
            format: ArchiveFormat::TarGz,
        },
    };

    let err = updater
        .download_and_install(
            &update,
            &InstallTarget::LinuxBinary(target_bin.clone()),
            &cancelled,
            None,
        )
        .await
        .expect_err("cancelled");
    assert_eq!(err, UpdateError::Cancelled);
    assert_eq!(fs::read(&target_bin).expect("bin intact"), b"original-bin");
    assert_eq!(fs::read_dir(&cache_dir).expect("cache cleaned").count(), 0);
}

#[test]
fn path_traversal_archives_are_blocked_before_touching_target() {
    let temp = TempDir::new().expect("tempdir");
    let zip_path = temp.path().join("evil.zip");
    fs::write(&zip_path, build_zip_with_traversal()).expect("write zip");
    let err = extract_archive_safe(
        &zip_path,
        &temp.path().join("out_zip"),
        ArchiveFormat::Zip,
        1024 * 1024,
    )
    .expect_err("zip-slip must fail");
    assert!(matches!(err, ToolchainError::PathTraversalBlocked { .. }));
    assert!(!temp.path().join("evil.txt").exists());

    let tar_path = temp.path().join("evil.tar.gz");
    fs::write(&tar_path, build_tar_gz_with_traversal()).expect("write tar");
    let err = extract_archive_safe(
        &tar_path,
        &temp.path().join("out_tar"),
        ArchiveFormat::TarGz,
        1024 * 1024,
    )
    .expect_err("tar-slip must fail");
    assert!(matches!(err, ToolchainError::PathTraversalBlocked { .. }));
    assert!(!temp.path().join("evil.txt").exists());
}

#[test]
fn macos_swap_rolls_back_on_step_two_failure() {
    let temp = TempDir::new().expect("tempdir");
    let apps = temp.path().join("Applications");
    let target = apps.join("Kova.app");
    let staged = apps.join(".kova-update-staging/Kova.app");
    let backup = apps.join(".Kova.app.backup");

    write_mock_macos_bundle(&target, b"v0.1.0-original", b"<plist>0.1.0</plist>");
    write_mock_macos_bundle(&staged, b"v0.2.0-staged", b"<plist>0.2.0</plist>");

    let err = swap_macos_bundle_with(&staged, &target, &backup, |src, dst| {
        if src == staged && dst == target {
            return Err(io::Error::other("simulated rename fault"));
        }
        fs::rename(src, dst)
    })
    .expect_err("simulated fault must fail");

    assert!(matches!(err, UpdateError::InstallFailed { .. }));
    assert!(target.is_dir(), "original Kova.app must be restored");
    assert!(!backup.exists(), "backup must be moved back to target");
    assert_eq!(
        fs::read(target.join("Contents/MacOS/kova")).expect("read restored"),
        b"v0.1.0-original"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn permission_denied_on_readonly_parent_aborts_before_download() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().expect("tempdir");
    let readonly_dir = temp.path().join("readonly_apps");
    let bundle = readonly_dir.join("Kova.app");
    write_mock_macos_bundle(&bundle, b"v0.1.0", b"<plist>0.1.0</plist>");

    // Make parent directory read-only (`0o555`).
    fs::set_permissions(&readonly_dir, fs::Permissions::from_mode(0o555)).expect("chmod 0o555");

    let transport = MockTransport::default();
    let config = UpdaterConfig::with_cache_dir(temp.path().join("cache")).expect("config");
    let updater = Updater::new(config, transport);
    let update = AvailableUpdate {
        current_version: SemVer::parse("0.1.0").expect("v0.1.0"),
        latest_version: SemVer::parse("0.2.0").expect("v0.2.0"),
        release_date: None,
        artifact: kova_toolchain::updater::ReleaseArtifact {
            name: "kova-0.2.0-macos-arm64.zip".to_owned(),
            size: 128,
            sha256: "a".repeat(64),
            url: "https://updates.example.com/kova.zip".to_owned(),
            format: ArchiveFormat::Zip,
        },
    };
    let cancelled = AtomicBool::new(false);
    let result = updater
        .download_and_install(
            &update,
            &InstallTarget::MacOsAppBundle(bundle.clone()),
            &cancelled,
            None,
        )
        .await;

    // Restore write permission so TempDir cleanup succeeds.
    fs::set_permissions(&readonly_dir, fs::Permissions::from_mode(0o755)).expect("restore perms");

    assert!(
        matches!(result, Err(UpdateError::PermissionDenied { .. })),
        "expected PermissionDenied, got {result:?}"
    );
    assert_eq!(
        fs::read(bundle.join("Contents/MacOS/kova")).expect("intact"),
        b"v0.1.0"
    );
}

#[test]
fn macos_install_target_resolution_and_relaunch_commands() {
    let in_bundle = resolve_macos_install_target(
        Some(Path::new(
            "/Users/dev/Applications/Kova.app/Contents/MacOS/kova",
        )),
        Some(Path::new("/Users/dev")),
    )
    .expect("in bundle");
    assert_eq!(
        in_bundle,
        InstallTarget::MacOsAppBundle(PathBuf::from("/Users/dev/Applications/Kova.app"))
    );

    let standalone = resolve_macos_install_target(
        Some(Path::new("/Users/dev/src/kova/target/release/kova")),
        Some(Path::new("/Users/dev")),
    )
    .expect("standalone fallback");
    assert_eq!(
        standalone,
        InstallTarget::MacOsAppBundle(PathBuf::from("/Users/dev/Applications/Kova.app"))
    );

    // Paths with spaces and shell metacharacters stay isolated as positional arguments.
    let weird_bundle =
        InstallTarget::MacOsAppBundle(PathBuf::from("/Users/a b/Applications/Kova $(evil).app"));
    let weird_proj = Path::new("/Users/a b/work/$(id)'quote");
    let mac_spec = build_relaunch_command(&weird_bundle, Some(weird_proj), 4242);
    assert_eq!(mac_spec.program, PathBuf::from("/bin/sh"));
    assert_eq!(mac_spec.args[0], "-c");
    assert!(
        mac_spec.args[1]
            .to_string_lossy()
            .contains("open -n \"$app\" --args \"$proj\"")
    );
    assert_eq!(mac_spec.args[3], "4242");
    assert_eq!(mac_spec.args[4], weird_bundle.path().as_os_str());
    assert_eq!(mac_spec.args[5], weird_proj.as_os_str());

    let linux_bin = InstallTarget::LinuxBinary(PathBuf::from("/home/dev/.local/bin/kova"));
    let linux_spec = build_relaunch_command(&linux_bin, None, 99);
    assert!(
        linux_spec.args[1]
            .to_string_lossy()
            .contains("exec \"$bin\"")
    );
    assert_eq!(linux_spec.args.len(), 5);
    assert_eq!(linux_spec.args[4], linux_bin.path().as_os_str());
}
