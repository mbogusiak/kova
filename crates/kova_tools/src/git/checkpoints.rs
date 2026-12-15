//! Lightweight local Shadow Checkpoints stored under `~/.cache/kova/checkpoints/` (`KOVA-157`).
//!
//! Captures modified, staged, deleted, and untracked working-tree files into a fast local snapshot
//! without touching `git stash` or repository history, enabling 1-click undo before or after large
//! agent edits or hunk reverts.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::error::GitError;

/// Maximum single file size captured in a shadow checkpoint (10 MiB).
const MAX_CHECKPOINT_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum number of retained checkpoints per workspace root.
const MAX_RETAINED_CHECKPOINTS: usize = 20;

/// Metadata for a single file captured in a [`ShadowCheckpoint`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointFileEntry {
    /// Repository-relative POSIX-style path.
    pub rel_path: String,
    /// `true` when the file existed on disk at snapshot time; `false` if deleted.
    pub existed: bool,
    /// Size of the captured file in bytes (`0` when `existed == false`).
    pub size_bytes: u64,
}

/// Manifest of a saved Shadow Checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowCheckpoint {
    /// Unique checkpoint identifier (sortable descending by timestamp).
    pub id: String,
    /// Human-readable label (e.g. `"Before revert hunk"` or `"Manual snapshot"`).
    pub label: String,
    /// Unix epoch timestamp in seconds when the checkpoint was created.
    pub created_at_secs: u64,
    /// Optional branch name at capture time.
    pub branch: Option<String>,
    /// Number of captured files.
    pub file_count: usize,
    /// Captured file entries.
    pub files: Vec<CheckpointFileEntry>,
}

/// Computes a stable FNV-1a 64-bit hex digest for a workspace path.
fn workspace_cache_key(root: &Path) -> String {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Returns the default base directory for shadow checkpoints (`~/.cache/kova/checkpoints`).
#[must_use]
pub fn default_checkpoints_base_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map_or_else(std::env::temp_dir, PathBuf::from);
    home.join(".cache").join("kova").join("checkpoints")
}

fn workspace_checkpoints_dir(base_dir: &Path, root: &Path) -> PathBuf {
    base_dir.join(workspace_cache_key(root))
}

fn is_safe_relative_path(path: &Path) -> bool {
    if path.is_absolute() {
        return false;
    }
    path.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

fn current_branch_name(root: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if branch.is_empty() || branch == "HEAD" {
        None
    } else {
        Some(branch)
    }
}

/// Collects repository-relative paths of all modified, staged, deleted, and untracked files
/// via `git status --porcelain=v1 -z -uall`.
fn dirty_workspace_paths(root: &Path) -> Result<Vec<String>, GitError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .output()?;
    if !output.status.success() {
        return Err(GitError::RemoteCommandFailed {
            op: "status",
            message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }

    let mut paths = BTreeSet::new();
    let mut parts = output.stdout.split(|b| *b == 0);
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let status_x = entry[0];
        let status_y = entry[1];
        let path_str = String::from_utf8_lossy(&entry[3..]).to_string();
        if !path_str.is_empty() {
            paths.insert(path_str);
        }
        // Renames/copies emit an extra NUL-terminated original path entry.
        if matches!(status_x, b'R' | b'C') || matches!(status_y, b'R' | b'C') {
            if let Some(orig) = parts.next() {
                let orig_str = String::from_utf8_lossy(orig).to_string();
                if !orig_str.is_empty() {
                    paths.insert(orig_str);
                }
            }
        }
    }
    Ok(paths.into_iter().collect())
}

/// Creates a lightweight shadow checkpoint for all dirty files in `root` under the default cache.
///
/// # Errors
/// Returns [`GitError`] if `git status` fails or writing the checkpoint manifest/files fails.
pub fn create_shadow_checkpoint(root: &Path, label: &str) -> Result<ShadowCheckpoint, GitError> {
    create_shadow_checkpoint_in(&default_checkpoints_base_dir(), root, label)
}

/// Creates a lightweight shadow checkpoint in an explicit `base_dir` (useful for tests).
///
/// # Errors
/// Returns [`GitError`] if `git status` fails or writing the checkpoint manifest/files fails.
pub fn create_shadow_checkpoint_in(
    base_dir: &Path,
    root: &Path,
    label: &str,
) -> Result<ShadowCheckpoint, GitError> {
    let dirty_paths = dirty_workspace_paths(root)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let created_at_secs = now.as_secs();
    let id = format!("cp-{:016}-{:09}", created_at_secs, now.subsec_nanos());
    let ws_dir = workspace_checkpoints_dir(base_dir, root);
    let cp_dir = ws_dir.join(&id);
    let files_dir = cp_dir.join("files");
    fs::create_dir_all(&files_dir)?;

    let mut entries = Vec::with_capacity(dirty_paths.len());
    for rel in dirty_paths {
        let rel_path = Path::new(&rel);
        if !is_safe_relative_path(rel_path) {
            continue;
        }
        let abs_src = root.join(rel_path);
        match fs::metadata(&abs_src) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_CHECKPOINT_FILE_BYTES => {
                let dest = files_dir.join(rel_path);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&abs_src, &dest)?;
                entries.push(CheckpointFileEntry {
                    rel_path: rel,
                    existed: true,
                    size_bytes: meta.len(),
                });
            }
            Ok(_) => {
                // Skip directories or oversized binary files.
            }
            Err(_) => {
                entries.push(CheckpointFileEntry {
                    rel_path: rel,
                    existed: false,
                    size_bytes: 0,
                });
            }
        }
    }

    let checkpoint = ShadowCheckpoint {
        id,
        label: if label.trim().is_empty() {
            "Manual snapshot".to_owned()
        } else {
            label.trim().to_owned()
        },
        created_at_secs,
        branch: current_branch_name(root),
        file_count: entries.len(),
        files: entries,
    };

    let manifest_path = cp_dir.join("manifest.json");
    let json =
        serde_json::to_vec_pretty(&checkpoint).map_err(|err| GitError::RemoteCommandFailed {
            op: "checkpoint",
            message: err.to_string(),
        })?;
    fs::write(&manifest_path, json)?;

    prune_old_checkpoints(&ws_dir, MAX_RETAINED_CHECKPOINTS);
    Ok(checkpoint)
}

fn prune_old_checkpoints(ws_dir: &Path, max_retained: usize) {
    let Ok(read_dir) = fs::read_dir(ws_dir) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    if dirs.len() <= max_retained {
        return;
    }
    dirs.sort();
    let excess = dirs.len().saturating_sub(max_retained);
    for old_dir in dirs.into_iter().take(excess) {
        drop(fs::remove_dir_all(old_dir));
    }
}

/// Lists all saved shadow checkpoints for `root` from newest to oldest.
#[must_use]
pub fn list_shadow_checkpoints(root: &Path) -> Vec<ShadowCheckpoint> {
    list_shadow_checkpoints_in(&default_checkpoints_base_dir(), root)
}

/// Lists all saved shadow checkpoints for `root` in `base_dir` from newest to oldest.
#[must_use]
pub fn list_shadow_checkpoints_in(base_dir: &Path, root: &Path) -> Vec<ShadowCheckpoint> {
    let ws_dir = workspace_checkpoints_dir(base_dir, root);
    let Ok(read_dir) = fs::read_dir(&ws_dir) else {
        return Vec::new();
    };
    let mut checkpoints = Vec::new();
    for entry in read_dir.filter_map(Result::ok) {
        let manifest_path = entry.path().join("manifest.json");
        let Ok(bytes) = fs::read(&manifest_path) else {
            continue;
        };
        if let Ok(cp) = serde_json::from_slice::<ShadowCheckpoint>(&bytes) {
            checkpoints.push(cp);
        }
    }
    checkpoints.sort_by(|a, b| b.id.cmp(&a.id));
    checkpoints
}

/// Restores a specific shadow checkpoint by `checkpoint_id` into `root`.
///
/// Returns the number of restored/removed files.
///
/// # Errors
/// Returns [`GitError`] if the checkpoint manifest is missing or file restoration fails.
pub fn restore_shadow_checkpoint(root: &Path, checkpoint_id: &str) -> Result<usize, GitError> {
    restore_shadow_checkpoint_in(&default_checkpoints_base_dir(), root, checkpoint_id)
}

/// Restores a specific shadow checkpoint from `base_dir` into `root`.
///
/// # Errors
/// Returns [`GitError`] if the checkpoint manifest is missing or file restoration fails.
pub fn restore_shadow_checkpoint_in(
    base_dir: &Path,
    root: &Path,
    checkpoint_id: &str,
) -> Result<usize, GitError> {
    let cp_dir = workspace_checkpoints_dir(base_dir, root).join(checkpoint_id);
    let manifest_path = cp_dir.join("manifest.json");
    let bytes = fs::read(&manifest_path)?;
    let manifest: ShadowCheckpoint =
        serde_json::from_slice(&bytes).map_err(|err| GitError::RemoteCommandFailed {
            op: "checkpoint",
            message: err.to_string(),
        })?;

    let files_dir = cp_dir.join("files");
    let mut restored = 0usize;
    for entry in &manifest.files {
        let rel_path = Path::new(&entry.rel_path);
        if !is_safe_relative_path(rel_path) {
            continue;
        }
        let target = root.join(rel_path);
        if entry.existed {
            let src = files_dir.join(rel_path);
            if src.is_file() {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&src, &target)?;
                restored += 1;
            }
        } else if target.exists() {
            fs::remove_file(&target)?;
            restored += 1;
        }
    }
    Ok(restored)
}

/// Restores the most recent shadow checkpoint for `root`.
///
/// # Errors
/// Returns [`GitError`] if no checkpoint exists or restoring fails.
pub fn restore_latest_shadow_checkpoint(
    root: &Path,
) -> Result<(ShadowCheckpoint, usize), GitError> {
    restore_latest_shadow_checkpoint_in(&default_checkpoints_base_dir(), root)
}

/// Restores the most recent shadow checkpoint for `root` from `base_dir`.
///
/// # Errors
/// Returns [`GitError`] if no checkpoint exists or restoring fails.
pub fn restore_latest_shadow_checkpoint_in(
    base_dir: &Path,
    root: &Path,
) -> Result<(ShadowCheckpoint, usize), GitError> {
    let checkpoints = list_shadow_checkpoints_in(base_dir, root);
    let Some(latest) = checkpoints.into_iter().next() else {
        return Err(GitError::RemoteCommandFailed {
            op: "checkpoint",
            message: "no shadow checkpoints available for this worktree".to_owned(),
        });
    };
    let restored = restore_shadow_checkpoint_in(base_dir, root, &latest.id)?;
    Ok((latest, restored))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_temp_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "Kova Test"]);
        run(&["config", "user.email", "kova@example.com"]);
        fs::write(dir.path().join("app.txt"), "v1\n").expect("write");
        run(&["add", "app.txt"]);
        run(&["commit", "-m", "init"]);
        dir
    }

    #[test]
    fn shadow_checkpoint_captures_and_restores_modified_and_untracked_files() {
        let repo = init_temp_repo();
        let cache = tempfile::tempdir().expect("cache");

        fs::write(repo.path().join("app.txt"), "v2-before-agent\n").expect("write");
        fs::write(repo.path().join("notes.md"), "draft\n").expect("write");

        let cp = create_shadow_checkpoint_in(cache.path(), repo.path(), "Before agent run")
            .expect("create checkpoint");
        assert_eq!(cp.label, "Before agent run");
        assert_eq!(cp.file_count, 2);
        assert_eq!(cp.branch.as_deref(), Some("main"));

        // Simulate destructive agent edits.
        fs::write(repo.path().join("app.txt"), "broken\n").expect("overwrite");
        fs::remove_file(repo.path().join("notes.md")).expect("remove");

        let (restored_cp, count) =
            restore_latest_shadow_checkpoint_in(cache.path(), repo.path()).expect("restore");
        assert_eq!(restored_cp.id, cp.id);
        assert_eq!(count, 2);
        assert_eq!(
            fs::read_to_string(repo.path().join("app.txt")).expect("read"),
            "v2-before-agent\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("notes.md")).expect("read"),
            "draft\n"
        );
    }

    #[test]
    fn list_checkpoints_returns_newest_first() {
        let repo = init_temp_repo();
        let cache = tempfile::tempdir().expect("cache");

        fs::write(repo.path().join("app.txt"), "a\n").expect("write");
        let first = create_shadow_checkpoint_in(cache.path(), repo.path(), "First").expect("first");
        std::thread::sleep(std::time::Duration::from_millis(2));
        fs::write(repo.path().join("app.txt"), "b\n").expect("write");
        let second =
            create_shadow_checkpoint_in(cache.path(), repo.path(), "Second").expect("second");

        let list = list_shadow_checkpoints_in(cache.path(), repo.path());
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, second.id);
        assert_eq!(list[1].id, first.id);
    }
}
