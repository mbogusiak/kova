//! Install target resolution, atomic self-update swaps with rollback, and detached relaunch (`KOVA-072`).

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use super::UpdateError;
use super::semver::SemVer;
use crate::download::{ArchiveFormat, extract_archive_safe};
use crate::error::ToolchainError;

static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Installation destination replaced atomically by the self-updater.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTarget {
    /// macOS `.app` bundle (typically `~/Applications/Kova.app` or running `<Name>.app`).
    MacOsAppBundle(PathBuf),
    /// Linux `kova` executable binary path.
    LinuxBinary(PathBuf),
}

impl InstallTarget {
    /// Detects the active installation target on the current host.
    ///
    /// - **macOS:** if `current_exe()` resides inside `<dir>/<Name>.app/Contents/MacOS/<bin>`,
    ///   returns `MacOsAppBundle(<dir>/<Name>.app)`; otherwise defaults to
    ///   `$HOME/Applications/Kova.app`.
    /// - **Linux:** resolves and canonicalizes `current_exe()`.
    ///
    /// # Errors
    /// Returns [`UpdateError::UnsupportedPlatform`] on unsupported OSes, or
    /// [`UpdateError::InstallFailed`] if the executable or home directory cannot be resolved.
    pub fn detect() -> Result<Self, UpdateError> {
        if cfg!(target_os = "macos") {
            let exe = std::env::current_exe().ok();
            let home = std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            resolve_macos_install_target(exe.as_deref(), home.as_deref())
        } else if cfg!(target_os = "linux") {
            let exe = std::env::current_exe().map_err(|err| UpdateError::InstallFailed {
                reason: format!("cannot determine running executable path: {err}"),
            })?;
            let canonical = fs::canonicalize(&exe).unwrap_or(exe);
            Ok(Self::LinuxBinary(canonical))
        } else {
            Err(UpdateError::UnsupportedPlatform {
                os: std::env::consts::OS.to_owned(),
                arch: std::env::consts::ARCH.to_owned(),
            })
        }
    }

    /// Full filesystem path of the `.app` bundle or binary.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::MacOsAppBundle(path) | Self::LinuxBinary(path) => path,
        }
    }

    /// Parent directory of the installation target.
    ///
    /// # Errors
    /// Returns [`UpdateError::InstallFailed`] if the target path has no parent directory.
    pub fn parent_dir(&self) -> Result<&Path, UpdateError> {
        self.path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| UpdateError::InstallFailed {
                reason: format!(
                    "install target `{}` has no parent directory",
                    self.path().display()
                ),
            })
    }
}

/// Resolves the macOS `.app` install target from an optional executable path and `$HOME`.
///
/// Exposed for deterministic unit testing across platforms.
///
/// # Errors
/// Returns [`UpdateError::InstallFailed`] if `exe` is not inside an `.app` bundle and
/// `home` is missing or relative.
pub fn resolve_macos_install_target(
    exe: Option<&Path>,
    home: Option<&Path>,
) -> Result<InstallTarget, UpdateError> {
    if let Some(exe_path) = exe
        && let Some(bundle) = enclosing_app_bundle(exe_path)
    {
        return Ok(InstallTarget::MacOsAppBundle(bundle));
    }

    let home_dir = home
        .filter(|p| p.is_absolute())
        .ok_or_else(|| UpdateError::InstallFailed {
            reason: "cannot determine HOME directory for ~/Applications/Kova.app".to_owned(),
        })?;
    Ok(InstallTarget::MacOsAppBundle(
        home_dir.join("Applications").join("Kova.app"),
    ))
}

fn enclosing_app_bundle(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name() != Some(OsStr::new("MacOS")) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name() != Some(OsStr::new("Contents")) {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    if bundle_dir.extension() != Some(OsStr::new("app")) {
        return None;
    }
    Some(bundle_dir.to_path_buf())
}

/// Sub-phase reported while extracting and installing an already-verified archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallPhase {
    /// Extracting the verified archive into staging.
    Extracting,
    /// Performing the atomic filesystem swap.
    Installing,
}

/// Verifies that the parent directory of `target` exists (creating it if missing) and is writable.
///
/// # Errors
/// Returns [`UpdateError::PermissionDenied`] if creating or writing in the parent directory
/// is rejected by OS permissions or a read-only filesystem, or [`UpdateError::InstallFailed`]
/// on other filesystem errors.
pub fn ensure_parent_writable(target: &InstallTarget) -> Result<(), UpdateError> {
    let parent = target.parent_dir()?;
    if !parent.exists()
        && let Err(err) = fs::create_dir_all(parent)
    {
        return Err(map_fs_error(target, parent, &err));
    }

    let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    let probe_path = parent.join(format!(".kova-write-probe-{}-{seq}", std::process::id()));
    let probe = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path);
    match probe {
        Ok(file) => {
            drop(file);
            drop(fs::remove_file(&probe_path));
            Ok(())
        }
        Err(err) => Err(map_fs_error(target, parent, &err)),
    }
}

/// Best-effort cleanup of stale backup or staged binary artifacts left by an interrupted update.
pub fn cleanup_stale_backups(target: &InstallTarget) {
    let Ok(parent) = target.parent_dir() else {
        return;
    };
    match target {
        InstallTarget::MacOsAppBundle(bundle) => {
            if let Some(backup) = macos_backup_path(bundle)
                && backup.exists()
            {
                drop(fs::remove_dir_all(backup));
            }
        }
        InstallTarget::LinuxBinary(_) => {
            if let Ok(entries) = fs::read_dir(parent) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with(".kova.new.") {
                        drop(fs::remove_file(entry.path()));
                    }
                }
            }
        }
    }
}

/// Extracts a SHA-256-verified archive into a same-filesystem staging directory and validates
/// its layout without modifying `target`.
///
/// Call [`StagedUpdate::commit`] to perform the atomic swap. Dropping [`StagedUpdate`] without
/// committing automatically deletes the staging directory.
///
/// # Errors
/// Returns [`UpdateError::PermissionDenied`], [`UpdateError::InstallFailed`], or
/// [`UpdateError::InvalidManifest`] if staging, extraction, or layout validation fails.
pub fn stage_from_archive(
    archive_path: &Path,
    format: ArchiveFormat,
    version: &SemVer,
    target: &InstallTarget,
    max_unpacked_bytes: u64,
) -> Result<StagedUpdate, UpdateError> {
    ensure_parent_writable(target)?;
    let parent = target.parent_dir()?;
    let staging_dir = create_unique_dir(parent, ".kova-update")?;
    let staging_guard = CleanupDirGuard::new(staging_dir.clone());

    extract_archive_safe(archive_path, &staging_dir, format, max_unpacked_bytes)
        .map_err(map_extract_error)?;

    match target {
        InstallTarget::MacOsAppBundle(target_bundle) => {
            let apple_double = staging_dir.join("__MACOSX");
            if apple_double.exists() {
                drop(fs::remove_dir_all(&apple_double));
            }
            let staged_app = staging_dir.join("Kova.app");
            if !staged_app.is_dir() {
                return Err(UpdateError::InstallFailed {
                    reason: "extracted macOS archive does not contain `Kova.app`".to_owned(),
                });
            }
            let staged_bin = staged_app.join("Contents").join("MacOS").join("kova");
            let staged_plist = staged_app.join("Contents").join("Info.plist");
            if !staged_bin.is_file() {
                return Err(UpdateError::InstallFailed {
                    reason: "extracted `Kova.app` is missing `Contents/MacOS/kova`".to_owned(),
                });
            }
            if !staged_plist.is_file() {
                return Err(UpdateError::InstallFailed {
                    reason: "extracted `Kova.app` is missing `Contents/Info.plist`".to_owned(),
                });
            }
            ensure_executable_mode(&staged_bin)?;

            Ok(StagedUpdate {
                _staging_guard: staging_guard,
                payload: StagedPayload::MacOs {
                    staged_app,
                    target_bundle: target_bundle.clone(),
                },
            })
        }
        InstallTarget::LinuxBinary(target_bin) => {
            let extracted_bin = locate_linux_extracted_binary(&staging_dir, version)?;
            let meta = fs::metadata(&extracted_bin).map_err(|err| UpdateError::InstallFailed {
                reason: format!(
                    "cannot inspect extracted binary `{}`: {err}",
                    extracted_bin.display()
                ),
            })?;
            if !meta.is_file() || meta.len() == 0 {
                return Err(UpdateError::InstallFailed {
                    reason: format!(
                        "extracted binary `{}` is empty or not a regular file",
                        extracted_bin.display()
                    ),
                });
            }
            Ok(StagedUpdate {
                _staging_guard: staging_guard,
                payload: StagedPayload::Linux {
                    extracted_bin,
                    parent: parent.to_path_buf(),
                    target_bin: target_bin.clone(),
                },
            })
        }
    }
}

/// Validated update payload staged on the same filesystem as its destination.
#[derive(Debug)]
pub struct StagedUpdate {
    _staging_guard: CleanupDirGuard,
    payload: StagedPayload,
}

#[derive(Debug)]
enum StagedPayload {
    MacOs {
        staged_app: PathBuf,
        target_bundle: PathBuf,
    },
    Linux {
        extracted_bin: PathBuf,
        parent: PathBuf,
        target_bin: PathBuf,
    },
}

impl StagedUpdate {
    /// Atomically swaps the staged payload into the installation target and cleans up staging.
    ///
    /// # Errors
    /// Returns [`UpdateError::PermissionDenied`] or [`UpdateError::InstallFailed`] if the
    /// replacement fails (with automatic rollback on macOS when possible).
    pub fn commit(self) -> Result<(), UpdateError> {
        let Self {
            _staging_guard,
            payload,
        } = self;
        match payload {
            StagedPayload::MacOs {
                staged_app,
                target_bundle,
            } => commit_macos_bundle(&staged_app, &target_bundle),
            StagedPayload::Linux {
                extracted_bin,
                parent,
                target_bin,
            } => commit_linux_binary(&extracted_bin, &parent, &target_bin),
        }
    }
}

/// Extracts a SHA-256-verified archive into a same-filesystem staging directory and atomically
/// replaces `target`.
///
/// # Errors
/// Returns [`UpdateError::PermissionDenied`], [`UpdateError::InstallFailed`], or
/// [`UpdateError::InvalidManifest`] if extraction, validation, or replacement fails.
pub fn install_from_archive<F>(
    archive_path: &Path,
    format: ArchiveFormat,
    version: &SemVer,
    target: &InstallTarget,
    max_unpacked_bytes: u64,
    mut on_phase: F,
) -> Result<(), UpdateError>
where
    F: FnMut(InstallPhase),
{
    on_phase(InstallPhase::Extracting);
    let staged = stage_from_archive(archive_path, format, version, target, max_unpacked_bytes)?;
    on_phase(InstallPhase::Installing);
    staged.commit()
}

fn commit_macos_bundle(staged_app: &Path, target_bundle: &Path) -> Result<(), UpdateError> {
    let backup_path =
        macos_backup_path(target_bundle).ok_or_else(|| UpdateError::InstallFailed {
            reason: format!(
                "invalid macOS app bundle target `{}`",
                target_bundle.display()
            ),
        })?;
    if backup_path.exists() {
        fs::remove_dir_all(&backup_path).map_err(|err| {
            map_fs_error(
                &InstallTarget::MacOsAppBundle(target_bundle.to_path_buf()),
                &backup_path,
                &err,
            )
        })?;
    }

    swap_macos_bundle_with(staged_app, target_bundle, &backup_path, |src, dst| {
        fs::rename(src, dst)
    })?;

    if backup_path.exists() {
        drop(fs::remove_dir_all(&backup_path));
    }
    Ok(())
}

/// Atomically swaps `staged_app` into `target_bundle` using `backup_path` for rollback.
///
/// Parameterized over `rename_fn` so rollback behavior can be verified deterministically in tests.
///
/// # Errors
/// Returns [`UpdateError::PermissionDenied`] or [`UpdateError::InstallFailed`] if moving the
/// existing bundle or staged bundle fails. When step 2 fails after step 1 succeeded, automatically
/// restores `backup_path` back to `target_bundle`.
pub fn swap_macos_bundle_with<R>(
    staged_app: &Path,
    target_bundle: &Path,
    backup_path: &Path,
    mut rename_fn: R,
) -> Result<(), UpdateError>
where
    R: FnMut(&Path, &Path) -> io::Result<()>,
{
    let target = InstallTarget::MacOsAppBundle(target_bundle.to_path_buf());
    let had_existing = target_bundle.exists();
    if had_existing && let Err(err) = rename_fn(target_bundle, backup_path) {
        return Err(map_fs_error(&target, target_bundle, &err));
    }

    if let Err(err) = rename_fn(staged_app, target_bundle) {
        if had_existing && backup_path.exists() {
            if let Err(rollback_err) = rename_fn(backup_path, target_bundle) {
                return Err(UpdateError::InstallFailed {
                    reason: format!(
                        "failed to move staged Kova.app into place ({err}); rollback also failed ({rollback_err})"
                    ),
                });
            }
            return Err(UpdateError::InstallFailed {
                reason: format!(
                    "failed to move staged Kova.app into place ({err}); original Kova.app restored"
                ),
            });
        }
        return Err(map_fs_error(&target, target_bundle, &err));
    }

    Ok(())
}

fn commit_linux_binary(
    extracted_bin: &Path,
    parent: &Path,
    target_bin: &Path,
) -> Result<(), UpdateError> {
    let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staged_bin = parent.join(format!(".kova.new.{}-{seq}", std::process::id()));
    let _staged_guard = CleanupFileGuard::new(staged_bin.clone());

    let target = InstallTarget::LinuxBinary(target_bin.to_path_buf());
    {
        let mut src = File::open(extracted_bin).map_err(|err| UpdateError::InstallFailed {
            reason: format!(
                "cannot open extracted binary `{}`: {err}",
                extracted_bin.display()
            ),
        })?;
        let mut dst =
            File::create(&staged_bin).map_err(|err| map_fs_error(&target, parent, &err))?;
        io::copy(&mut src, &mut dst).map_err(|err| map_fs_error(&target, &staged_bin, &err))?;
        dst.sync_all()
            .map_err(|err| map_fs_error(&target, &staged_bin, &err))?;
    }
    ensure_executable_mode(&staged_bin)?;

    fs::rename(&staged_bin, target_bin).map_err(|err| map_fs_error(&target, target_bin, &err))?;
    Ok(())
}

fn locate_linux_extracted_binary(
    staging_dir: &Path,
    version: &SemVer,
) -> Result<PathBuf, UpdateError> {
    let expected = staging_dir
        .join(format!("kova-{version}-linux-x86_64"))
        .join("kova");
    if expected.is_file() {
        return Ok(expected);
    }

    let mut candidates = Vec::new();
    let entries = fs::read_dir(staging_dir).map_err(|err| UpdateError::InstallFailed {
        reason: format!("cannot read staging directory: {err}"),
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let candidate = path.join("kova");
            if candidate.is_file() {
                candidates.push(candidate);
            }
        }
    }

    if candidates.len() == 1 {
        return Ok(candidates.remove(0));
    }

    Err(UpdateError::InstallFailed {
        reason: format!("extracted tarball missing `kova-{version}-linux-x86_64/kova` executable"),
    })
}

fn macos_backup_path(target_bundle: &Path) -> Option<PathBuf> {
    let parent = target_bundle.parent()?;
    let name = target_bundle.file_name()?.to_string_lossy();
    Some(parent.join(format!(".{name}.backup")))
}

fn create_unique_dir(parent: &Path, prefix: &str) -> Result<PathBuf, UpdateError> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("{prefix}-{pid}-{seq}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(UpdateError::InstallFailed {
                    reason: format!("cannot create staging directory `{}`: {err}", dir.display()),
                });
            }
        }
    }
    Err(UpdateError::InstallFailed {
        reason: "exhausted attempts creating unique staging directory".to_owned(),
    })
}

fn ensure_executable_mode(path: &Path) -> Result<(), UpdateError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(path, perms).map_err(|err| UpdateError::InstallFailed {
            reason: format!(
                "failed to set executable permissions on `{}`: {err}",
                path.display()
            ),
        })?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn map_fs_error(target: &InstallTarget, path: &Path, err: &io::Error) -> UpdateError {
    if matches!(
        err.kind(),
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
    ) {
        let hint = match target {
            InstallTarget::MacOsAppBundle(_) => {
                "Reinstall Kova into ~/Applications/Kova.app or choose a user-writable location."
                    .to_owned()
            }
            InstallTarget::LinuxBinary(_) => {
                "Move the kova binary to a user-writable directory such as ~/.local/bin/kova."
                    .to_owned()
            }
        };
        UpdateError::PermissionDenied {
            path: path.to_path_buf(),
            hint,
        }
    } else {
        UpdateError::InstallFailed {
            reason: format!("filesystem error at `{}`: {err}", path.display()),
        }
    }
}

fn map_extract_error(err: ToolchainError) -> UpdateError {
    match err {
        ToolchainError::PathTraversalBlocked { archive, entry } => UpdateError::InstallFailed {
            reason: format!("blocked unsafe archive entry `{entry}` in `{archive}`"),
        },
        ToolchainError::ArchiveExtraction { archive, reason } => UpdateError::InstallFailed {
            reason: format!("failed to extract `{archive}`: {reason}"),
        },
        ToolchainError::Cancelled => UpdateError::Cancelled,
        other => UpdateError::InstallFailed {
            reason: other.to_string(),
        },
    }
}

/// Portable representation of the detached relaunch command (used for testing & execution).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelaunchSpec {
    /// Helper executable (`/bin/sh`).
    pub program: PathBuf,
    /// Positional arguments passed to `/bin/sh` (never interpolated into the shell script).
    pub args: Vec<OsString>,
}

/// Builds a command-injection-safe detached relaunch specification for `target`.
///
/// Waits up to 5 seconds (`50 × 0.1 s`) for `current_pid` to exit, then launches the updated
/// bundle (`open -n "$app"`) on macOS or binary (`exec "$bin"`) on Linux, preserving
/// `project_root` when present.
#[must_use]
pub fn build_relaunch_command(
    target: &InstallTarget,
    project_root: Option<&Path>,
    current_pid: u32,
) -> RelaunchSpec {
    let (script, target_arg) = match (target, project_root) {
        (InstallTarget::MacOsAppBundle(bundle), Some(_)) => (
            "pid=\"$1\"; app=\"$2\"; proj=\"$3\"; i=0; while [ \"$i\" -lt 50 ] && kill -0 \"$pid\" 2>/dev/null; do sleep 0.1; i=$((i + 1)); done; exec open -n \"$app\" --args \"$proj\"",
            bundle.as_os_str().to_os_string(),
        ),
        (InstallTarget::MacOsAppBundle(bundle), None) => (
            "pid=\"$1\"; app=\"$2\"; i=0; while [ \"$i\" -lt 50 ] && kill -0 \"$pid\" 2>/dev/null; do sleep 0.1; i=$((i + 1)); done; exec open -n \"$app\"",
            bundle.as_os_str().to_os_string(),
        ),
        (InstallTarget::LinuxBinary(bin), Some(_)) => (
            "pid=\"$1\"; bin=\"$2\"; proj=\"$3\"; i=0; while [ \"$i\" -lt 50 ] && kill -0 \"$pid\" 2>/dev/null; do sleep 0.1; i=$((i + 1)); done; exec \"$bin\" \"$proj\"",
            bin.as_os_str().to_os_string(),
        ),
        (InstallTarget::LinuxBinary(bin), None) => (
            "pid=\"$1\"; bin=\"$2\"; i=0; while [ \"$i\" -lt 50 ] && kill -0 \"$pid\" 2>/dev/null; do sleep 0.1; i=$((i + 1)); done; exec \"$bin\"",
            bin.as_os_str().to_os_string(),
        ),
    };

    let mut args = vec![
        OsString::from("-c"),
        OsString::from(script),
        OsString::from("kova-relaunch"),
        OsString::from(current_pid.to_string()),
        target_arg,
    ];
    if let Some(root) = project_root {
        args.push(root.as_os_str().to_os_string());
    }

    RelaunchSpec {
        program: PathBuf::from("/bin/sh"),
        args,
    }
}

/// Spawns the detached relaunch helper with stdio redirected to `/dev/null`.
///
/// # Errors
/// Returns [`UpdateError::InstallFailed`] if `/bin/sh` fails to spawn.
pub fn spawn_relaunch(
    target: &InstallTarget,
    project_root: Option<&Path>,
) -> Result<(), UpdateError> {
    let spec = build_relaunch_command(target, project_root, std::process::id());
    let child = Command::new(&spec.program)
        .args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| UpdateError::InstallFailed {
            reason: format!("failed to spawn relaunch helper: {err}"),
        })?;
    drop(child);
    Ok(())
}

/// RAII guard removing a temporary directory on drop.
#[derive(Debug)]
pub(super) struct CleanupDirGuard {
    path: PathBuf,
}

impl CleanupDirGuard {
    pub(super) const fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for CleanupDirGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            drop(fs::remove_dir_all(&self.path));
        }
    }
}

struct CleanupFileGuard {
    path: PathBuf,
}

impl CleanupFileGuard {
    const fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for CleanupFileGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            drop(fs::remove_file(&self.path));
        }
    }
}
