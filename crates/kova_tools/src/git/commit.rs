//! Index writes (`stage` / `unstage`) and `commit`, all through `gix`.

use std::io::Write as _;
use std::path::Path;

use gix::bstr::{BStr, ByteSlice as _};
use gix::index::entry::{Flags, Mode, Stat};
use gix::object::tree::EntryKind;

use super::context_ops::GitContextOperation;
use super::diff::{DiffLineKind, DiffTarget, apply_hunk, build_file_diff, unified_lines};
use super::repo::GitRepository;
use super::{GitError, GitResult};

/// Explicit author/committer identity for [`GitRepository::commit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSignature {
    /// Display name.
    pub name: String,
    /// E-mail address.
    pub email: String,
}

/// Result of a successful commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSummary {
    /// Full hexadecimal id of the new commit.
    pub id: String,
    /// First line of the commit message.
    pub summary: String,
}

/// Result of [`GitRepository::commit_and_push`]: the local commit always succeeds when returned,
/// while pushing to the configured remote may succeed or fail independently without rolling back
/// the commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitAndPushOutcome {
    /// Summary of the newly recorded commit on `HEAD`.
    pub commit: CommitSummary,
    /// Output of `git push` on success, or the redacted error message on failure.
    pub push_result: Result<String, String>,
}

impl CommitSummary {
    /// Returns the 7-character abbreviated commit id.
    #[must_use]
    pub fn short_id(&self) -> &str {
        self.id.get(..7).unwrap_or(&self.id)
    }
}

impl GitRepository {
    /// Stages the working-tree state of `path` (`git add <path>`): a present file is
    /// hashed into the object database, a missing file is staged as deleted.
    ///
    /// Content is stored as-is (no clean filters such as `core.autocrlf`).
    ///
    /// # Errors
    /// Fails when the path is invalid or the index cannot be written.
    pub fn stage(&self, path: impl AsRef<Path>) -> GitResult<()> {
        let relative = self.relative_path(path)?;
        let absolute = self.absolute_path(&relative);
        let repo = self.local();
        let mut index = owned_index(&repo)?;
        remove_path(&mut index, &relative);

        match std::fs::symlink_metadata(&absolute) {
            Ok(meta) if meta.is_dir() => {
                return Err(GitError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("`{relative}` is a directory; stage its files instead"),
                )));
            }
            Ok(meta) => {
                let (data, mode) = if meta.file_type().is_symlink() {
                    let target = std::fs::read_link(&absolute)?;
                    (
                        target.to_string_lossy().into_owned().into_bytes(),
                        Mode::SYMLINK,
                    )
                } else {
                    let mode = if is_executable(&meta) {
                        Mode::FILE_EXECUTABLE
                    } else {
                        Mode::FILE
                    };
                    (std::fs::read(&absolute)?, mode)
                };
                let id = repo.write_blob(&data).map_err(GitError::gix)?.detach();
                let fs_meta = gix::index::fs::Metadata::from_path_no_follow(&absolute)?;
                let stat = Stat::from_fs(&fs_meta).unwrap_or_default();
                index.dangerously_push_entry(stat, id, Flags::empty(), mode, as_bstr(&relative));
                index.sort_entries();
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        write_index(&mut index)
    }

    /// Stages a single diff hunk (`hunk_idx`, 0-based in `IndexVsWorktree`) of `path` into
    /// the Git index without staging the remaining working-tree hunks.
    ///
    /// # Errors
    /// Fails when `path` is invalid, `hunk_idx` is out of bounds, or the index cannot be written.
    pub fn stage_hunk(&self, path: impl AsRef<Path>, hunk_idx: usize) -> GitResult<()> {
        let relative = self.relative_path(path)?;
        let absolute = self.absolute_path(&relative);
        let index_bytes = self.index_contents(&relative)?.unwrap_or_default();
        let worktree_bytes = self.worktree_contents(&relative)?;
        let base_text = String::from_utf8_lossy(&index_bytes);
        let target_text = String::from_utf8_lossy(&worktree_bytes);

        let diff = build_file_diff(&base_text, &target_text);
        let hunk = diff.hunks.get(hunk_idx).ok_or(GitError::InvalidHunkIndex {
            index: hunk_idx,
            count: diff.hunks.len(),
        })?;
        let patched = apply_hunk(&base_text, &target_text, hunk, false);

        let repo = self.local();
        let mut index = owned_index(&repo)?;
        let existing_mode = index
            .entries()
            .iter()
            .find(|entry| entry.stage_raw() == 0 && entry.path(&index) == as_bstr(&relative))
            .map(|entry| entry.mode);
        let mode = existing_mode.unwrap_or_else(|| match std::fs::symlink_metadata(&absolute) {
            Ok(meta) if is_executable(&meta) => Mode::FILE_EXECUTABLE,
            _ => Mode::FILE,
        });

        remove_path(&mut index, &relative);
        let deleted_whole_file = !absolute.exists() && patched.is_empty() && diff.hunks.len() == 1;
        if !deleted_whole_file {
            let id = repo
                .write_blob(patched.as_bytes())
                .map_err(GitError::gix)?
                .detach();
            // Only reuse filesystem stat when the staged blob exactly matches the worktree file.
            let stat = if patched.as_bytes() == worktree_bytes.as_slice() {
                gix::index::fs::Metadata::from_path_no_follow(&absolute)
                    .ok()
                    .and_then(|meta| Stat::from_fs(&meta).ok())
                    .unwrap_or_default()
            } else {
                Stat::default()
            };
            index.dangerously_push_entry(stat, id, Flags::empty(), mode, as_bstr(&relative));
            index.sort_entries();
        }
        write_index(&mut index)
    }

    /// Reverts a single diff hunk (`hunk_idx`, 0-based in `IndexVsWorktree`) in the working-tree
    /// file back to its index (or empty) state using an atomic write.
    ///
    /// # Errors
    /// Fails when `path` is invalid, `hunk_idx` is out of bounds, or the file cannot be written.
    pub fn revert_hunk(&self, path: impl AsRef<Path>, hunk_idx: usize) -> GitResult<()> {
        let relative = self.relative_path(path)?;
        let absolute = self.absolute_path(&relative);
        let index_bytes = self.index_contents(&relative)?.unwrap_or_default();
        let worktree_bytes = self.worktree_contents(&relative)?;
        let base_text = String::from_utf8_lossy(&index_bytes);
        let target_text = String::from_utf8_lossy(&worktree_bytes);

        let diff = build_file_diff(&base_text, &target_text);
        let hunk = diff.hunks.get(hunk_idx).ok_or(GitError::InvalidHunkIndex {
            index: hunk_idx,
            count: diff.hunks.len(),
        })?;
        let reverted = apply_hunk(&base_text, &target_text, hunk, true);
        write_atomic(&absolute, reverted.as_bytes())
    }

    /// Unstages a single diff hunk (`hunk_idx`, 0-based in `HeadVsIndex`) by replacing that hunk
    /// in the Git index with its `HEAD` (left-side) content.
    ///
    /// # Errors
    /// Fails when `path` is invalid, `hunk_idx` is out of bounds, or the index cannot be written.
    pub fn unstage_hunk(&self, path: impl AsRef<Path>, hunk_idx: usize) -> GitResult<()> {
        let relative = self.relative_path(path)?;
        let head_bytes = self.head_contents(&relative)?.unwrap_or_default();
        let index_bytes = self.index_contents(&relative)?.unwrap_or_default();
        let base_text = String::from_utf8_lossy(&head_bytes);
        let target_text = String::from_utf8_lossy(&index_bytes);

        let diff = build_file_diff(&base_text, &target_text);
        let hunk = diff.hunks.get(hunk_idx).ok_or(GitError::InvalidHunkIndex {
            index: hunk_idx,
            count: diff.hunks.len(),
        })?;
        let patched = apply_hunk(&base_text, &target_text, hunk, true);

        let repo = self.local();
        let mut index = owned_index(&repo)?;
        let existing_mode = index
            .entries()
            .iter()
            .find(|entry| entry.stage_raw() == 0 && entry.path(&index) == as_bstr(&relative))
            .map_or(Mode::FILE, |entry| entry.mode);
        remove_path(&mut index, &relative);
        let removed_new_file = head_bytes.is_empty() && patched.is_empty() && diff.hunks.len() == 1;
        if !removed_new_file {
            let id = repo
                .write_blob(patched.as_bytes())
                .map_err(GitError::gix)?
                .detach();
            index.dangerously_push_entry(
                Stat::default(),
                id,
                Flags::empty(),
                existing_mode,
                as_bstr(&relative),
            );
            index.sort_entries();
        }
        write_index(&mut index)
    }

    /// Unstages `path` (`git restore --staged <path>`): the index entry is reset to the
    /// `HEAD` version, or removed when the file is not in `HEAD`.
    ///
    /// # Errors
    /// Fails when the path is invalid or the index cannot be written.
    pub fn unstage(&self, path: impl AsRef<Path>) -> GitResult<()> {
        let relative = self.relative_path(path)?;
        let repo = self.local();
        let mut index = owned_index(&repo)?;
        remove_path(&mut index, &relative);

        let tree_id = repo.head_tree_id_or_empty().map_err(GitError::gix)?;
        let tree = repo.find_tree(tree_id).map_err(GitError::gix)?;
        if let Some(entry) = tree
            .lookup_entry_by_path(&relative)
            .map_err(GitError::gix)?
        {
            let mode = match entry.mode().kind() {
                EntryKind::BlobExecutable => Mode::FILE_EXECUTABLE,
                EntryKind::Link => Mode::SYMLINK,
                EntryKind::Commit => Mode::COMMIT,
                EntryKind::Blob | EntryKind::Tree => Mode::FILE,
            };
            // A zeroed stat forces the next status run to re-hash the working-tree file.
            index.dangerously_push_entry(
                Stat::default(),
                entry.object_id(),
                Flags::empty(),
                mode,
                as_bstr(&relative),
            );
            index.sort_entries();
        }
        write_index(&mut index)
    }

    /// Records the index as a new commit on `HEAD` (`git commit -m <message>`).
    ///
    /// Uses `signature` for author and committer, or the configured `user.name` /
    /// `user.email` when `None`.
    ///
    /// # Errors
    /// [`GitError::EmptyCommitMessage`], [`GitError::NothingToCommit`] when the index
    /// matches `HEAD`, [`GitError::MissingIdentity`], or object/ref write failures.
    pub fn commit(
        &self,
        message: &str,
        signature: Option<&CommitSignature>,
    ) -> GitResult<CommitSummary> {
        let message = message.trim();
        if message.is_empty() {
            return Err(GitError::EmptyCommitMessage);
        }
        let repo = self.local();
        let index = repo.index_or_empty().map_err(GitError::gix)?;

        let mut editor = repo
            .edit_tree(gix::ObjectId::empty_tree(repo.object_hash()))
            .map_err(GitError::gix)?;
        for entry in index.entries() {
            if entry.flags.contains(Flags::REMOVE) {
                continue;
            }
            let Some(mode) = entry.mode.to_tree_entry_mode() else {
                continue;
            };
            editor
                .upsert(entry.path(&index), mode.kind(), entry.id)
                .map_err(GitError::gix)?;
        }
        let tree_id = editor.write().map_err(GitError::gix)?.detach();

        let head_tree = repo
            .head_tree_id_or_empty()
            .map_err(GitError::gix)?
            .detach();
        if tree_id == head_tree {
            return Err(GitError::NothingToCommit);
        }
        let parents: Vec<gix::ObjectId> = repo
            .head()
            .map_err(GitError::gix)?
            .id()
            .map(gix::Id::detach)
            .into_iter()
            .collect();

        let (author, committer) = match signature {
            Some(sig) => {
                let actor = gix::actor::Signature {
                    name: sig.name.as_str().into(),
                    email: sig.email.as_str().into(),
                    time: gix::date::Time::now_local_or_utc(),
                };
                (actor.clone(), actor)
            }
            None => (configured(repo.author())?, configured(repo.committer())?),
        };
        let (mut author_buf, mut committer_buf) = (
            gix::date::parse::TimeBuf::default(),
            gix::date::parse::TimeBuf::default(),
        );
        let full_message = format!("{message}\n");
        let id = repo
            .commit_as(
                committer.to_ref(&mut committer_buf),
                author.to_ref(&mut author_buf),
                "HEAD",
                &full_message,
                tree_id,
                parents,
            )
            .map_err(GitError::gix)?;
        Ok(CommitSummary {
            id: id.to_string(),
            summary: message.lines().next().unwrap_or_default().to_owned(),
        })
    }

    /// Commits staged changes on `HEAD` and then pushes the current branch via
    /// [`GitContextOperation::Push`].
    ///
    /// If the push fails, the newly created local commit is preserved and reported in
    /// [`CommitAndPushOutcome::commit`] alongside `Err(message)` in
    /// [`CommitAndPushOutcome::push_result`].
    ///
    /// # Errors
    /// Fails with the same errors as [`Self::commit`] if creating the local commit fails.
    pub fn commit_and_push(
        &self,
        message: &str,
        signature: Option<&CommitSignature>,
    ) -> GitResult<CommitAndPushOutcome> {
        let commit = self.commit(message, signature)?;
        let push_result = self
            .run_context_operation(&GitContextOperation::Push)
            .map_err(|err| err.to_string());
        Ok(CommitAndPushOutcome {
            commit,
            push_result,
        })
    }

    /// Builds a deterministic summary of staged changes (file list + unified `HEAD` vs index diff)
    /// bounded to at most `max_bytes` UTF-8 bytes, suitable as prompt context for AI commit
    /// message generation.
    ///
    /// Returns an empty string when no files are staged or `max_bytes == 0`.
    ///
    /// # Errors
    /// Fails when repository status or staged blob contents cannot be read.
    pub fn staged_diff_summary(&self, max_bytes: usize) -> GitResult<String> {
        if max_bytes == 0 {
            return Ok(String::new());
        }
        let staged: Vec<_> = self
            .status()?
            .into_iter()
            .filter_map(|entry| entry.staged.map(|kind| (entry.path, kind)))
            .collect();
        if staged.is_empty() {
            return Ok(String::new());
        }

        let mut out = String::new();
        out.push_str("Staged files:\n");
        for (path, kind) in &staged {
            let line = format!("{} {path}\n", kind.code());
            if out.len().saturating_add(line.len()) > max_bytes {
                return Ok(truncate_utf8(&out, max_bytes));
            }
            out.push_str(&line);
        }

        for (path, _kind) in &staged {
            let (old_text, new_text, _) = self.diff_for_target(path, &DiffTarget::HeadVsIndex)?;
            let header = format!("\n--- a/{path}\n+++ b/{path}\n");
            if out.len().saturating_add(header.len()) > max_bytes {
                return Ok(truncate_utf8(&out, max_bytes));
            }
            out.push_str(&header);
            for line in unified_lines(&old_text, &new_text) {
                let prefix = match line.kind {
                    DiffLineKind::Context => ' ',
                    DiffLineKind::Added => '+',
                    DiffLineKind::Removed => '-',
                };
                let formatted = format!("{prefix}{}\n", line.text);
                if out.len().saturating_add(formatted.len()) > max_bytes {
                    return Ok(truncate_utf8(&out, max_bytes));
                }
                out.push_str(&formatted);
            }
        }
        Ok(out)
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn configured(
    identity: Option<gix::Result<gix::actor::SignatureRef<'_>>>,
) -> GitResult<gix::actor::Signature> {
    identity
        .ok_or(GitError::MissingIdentity)?
        .map_err(GitError::gix)?
        .to_owned()
        .map_err(GitError::gix)
}

pub(crate) fn as_bstr(relative: &str) -> &BStr {
    relative.as_bytes().as_bstr()
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> GitResult<()> {
    let parent = path.parent().ok_or_else(|| {
        GitError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("`{}` has no parent directory", path.display()),
        ))
    })?;
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.flush()?;
    temp.persist(path).map_err(|err| GitError::Io(err.error))?;
    Ok(())
}

fn owned_index(repo: &gix::Repository) -> GitResult<gix::index::File> {
    let shared = repo.index_or_empty().map_err(GitError::gix)?;
    Ok(gix::index::File::clone(&shared))
}

fn remove_path(index: &mut gix::index::File, relative: &str) {
    let target = as_bstr(relative);
    index.remove_entries(|_, path, _| path == target);
}

fn write_index(index: &mut gix::index::File) -> GitResult<()> {
    // The cached tree extension no longer matches the edited entries.
    drop(index.remove_tree());
    drop(index.remove_resolve_undo());
    index
        .write(
            gix::index::write::Options::default(),
            gix::fs::SharedPermissions::default(),
        )
        .map_err(GitError::gix)
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
const fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}
