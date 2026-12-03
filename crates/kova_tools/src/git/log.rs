//! Commit log (`git log`), commit changed-files listing, and historical commit file diff.

use std::collections::HashMap;
use std::path::Path;

use gix::bstr::ByteSlice as _;

use super::blame::civil_from_days;
use super::diff::{FileDiff, build_file_diff};
use super::repo::{ChangeKind, GitRepository};
use super::{GitError, GitResult};

/// One commit entry in the repository history (`git log`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommitLogEntry {
    /// Full hexadecimal commit id.
    pub id: String,
    /// 7-character abbreviated commit id.
    pub short_id: String,
    /// First line of the commit message.
    pub summary: String,
    /// Author display name.
    pub author: String,
    /// Author e-mail address.
    pub email: String,
    /// Author timestamp in seconds since the Unix epoch.
    pub time_seconds: i64,
    /// Author UTC offset in seconds.
    pub utc_offset_seconds: i32,
    /// Parent commit hexadecimal ids (empty for root commits).
    pub parent_ids: Vec<String>,
    /// Branch/tag labels pointing at this commit.
    pub refs: Vec<String>,
}

impl CommitLogEntry {
    /// Returns the commit author date in the author's time zone as `YYYY-MM-DD`.
    #[must_use]
    pub fn date_label(&self) -> String {
        let local = self.time_seconds + i64::from(self.utc_offset_seconds);
        let (year, month, day) = civil_from_days(local.div_euclid(86_400));
        format!("{year:04}-{month:02}-{day:02}")
    }
}

/// One file changed by a historical commit relative to its first parent (or empty tree).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommitFileChange {
    /// Repository-relative path in the commit (or removed path for deletions).
    pub path: String,
    /// Previous path when `kind == ChangeKind::Renamed`.
    pub old_path: Option<String>,
    /// Kind of change (`Added`, `Modified`, `Deleted`, or `Renamed`).
    pub kind: ChangeKind,
}

impl GitRepository {
    /// Walks commit history starting from `HEAD`, returning at most `limit` commits after
    /// skipping `offset`. Returns an empty vector on an unborn `HEAD`.
    ///
    /// # Errors
    /// Fails when references or commit objects cannot be read.
    pub fn commit_log(&self, limit: usize, offset: usize) -> GitResult<Vec<CommitLogEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let repo = self.local();
        let head = repo.head().map_err(GitError::gix)?;
        let Some(head_id) = head.id() else {
            return Ok(Vec::new());
        };
        let head_id = head_id.detach();
        let refs_by_commit = collect_refs_by_commit(&repo)?;

        let walk = repo.rev_walk([head_id]).all().map_err(GitError::gix)?;

        let mut entries = Vec::with_capacity(limit.min(128));
        for info in walk.skip(offset).take(limit) {
            let info = info.map_err(GitError::gix)?;
            let commit_id = info.id;
            let commit = repo.find_commit(commit_id).map_err(GitError::gix)?;
            let author = commit.author().map_err(GitError::gix)?;
            let time = author.time().map_err(GitError::gix)?;
            let message = commit.message().map_err(GitError::gix)?;
            let id_str = commit_id.to_string();
            let short_id = id_str.get(..7).unwrap_or(&id_str).to_owned();
            let parent_ids = commit
                .parent_ids()
                .map(|pid| pid.to_string())
                .collect::<Vec<_>>();
            let refs = refs_by_commit.get(&commit_id).cloned().unwrap_or_default();

            entries.push(CommitLogEntry {
                id: id_str,
                short_id,
                summary: message.summary().to_str_lossy().into_owned(),
                author: author.name.to_str_lossy().into_owned(),
                email: author.email.to_str_lossy().into_owned(),
                time_seconds: time.seconds,
                utc_offset_seconds: time.offset,
                parent_ids,
                refs,
            });
        }
        Ok(entries)
    }

    /// Reads the history of one file, optionally limiting commits to selected text changes.
    ///
    /// # Errors
    /// Fails when the path or commit metadata cannot be read.
    pub fn commit_log_for_path(
        &self,
        path: impl AsRef<Path>,
        selection: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> GitResult<Vec<CommitLogEntry>> {
        let ids = self.file_history_for_selection(path, selection, limit, offset)?;
        let repo = self.local();
        let refs_by_commit = collect_refs_by_commit(&repo)?;
        let mut entries = Vec::with_capacity(ids.len());
        for id in ids {
            let object_id = gix::ObjectId::from_hex(id.as_bytes()).map_err(GitError::gix)?;
            let commit = repo.find_commit(object_id).map_err(GitError::gix)?;
            let author = commit.author().map_err(GitError::gix)?;
            let time = author.time().map_err(GitError::gix)?;
            let message = commit.message().map_err(GitError::gix)?;
            let short_id = id.get(..7).unwrap_or(&id).to_owned();
            let parent_ids = commit.parent_ids().map(|pid| pid.to_string()).collect();
            let refs = refs_by_commit.get(&object_id).cloned().unwrap_or_default();
            entries.push(CommitLogEntry {
                id,
                short_id,
                summary: message.summary().to_str_lossy().into_owned(),
                author: author.name.to_str_lossy().into_owned(),
                email: author.email.to_str_lossy().into_owned(),
                time_seconds: time.seconds,
                utc_offset_seconds: time.offset,
                parent_ids,
                refs,
            });
        }
        Ok(entries)
    }

    /// Lists files changed in `commit_id` compared to its first parent (or empty tree for root
    /// commits).
    ///
    /// # Errors
    /// Fails when `commit_id` cannot be resolved or tree diffing fails.
    pub fn commit_files(&self, commit_id: &str) -> GitResult<Vec<CommitFileChange>> {
        let repo = self.local();
        let commit = resolve_commit(&repo, commit_id)?;
        let new_tree = commit.tree().map_err(GitError::gix)?;
        let old_tree = match commit.parent_ids().next() {
            Some(parent_id) => Some(
                repo.find_commit(parent_id)
                    .map_err(GitError::gix)?
                    .tree()
                    .map_err(GitError::gix)?,
            ),
            None => None,
        };

        let changes = repo
            .diff_tree_to_tree(old_tree.as_ref(), Some(&new_tree), None)
            .map_err(GitError::gix)?;

        let mut files = Vec::new();
        for change in changes {
            use gix::object::tree::diff::ChangeDetached;
            match change {
                ChangeDetached::Addition {
                    location,
                    entry_mode,
                    ..
                } if !entry_mode.is_tree() => {
                    files.push(CommitFileChange {
                        path: location.to_str_lossy().into_owned(),
                        old_path: None,
                        kind: ChangeKind::Added,
                    });
                }
                ChangeDetached::Deletion {
                    location,
                    entry_mode,
                    ..
                } if !entry_mode.is_tree() => {
                    files.push(CommitFileChange {
                        path: location.to_str_lossy().into_owned(),
                        old_path: None,
                        kind: ChangeKind::Deleted,
                    });
                }
                ChangeDetached::Modification {
                    location,
                    entry_mode,
                    ..
                } if !entry_mode.is_tree() => {
                    files.push(CommitFileChange {
                        path: location.to_str_lossy().into_owned(),
                        old_path: None,
                        kind: ChangeKind::Modified,
                    });
                }
                ChangeDetached::Rewrite {
                    source_location,
                    entry_mode,
                    location,
                    copy,
                    ..
                } if !entry_mode.is_tree() => {
                    let kind = if copy {
                        ChangeKind::Added
                    } else {
                        ChangeKind::Renamed
                    };
                    files.push(CommitFileChange {
                        path: location.to_str_lossy().into_owned(),
                        old_path: (!copy).then(|| source_location.to_str_lossy().into_owned()),
                        kind,
                    });
                }
                _ => {}
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// Computes a [`FileDiff`] for `path` in `commit_id` against its first parent (or empty
    /// tree for root commits).
    ///
    /// # Errors
    /// Fails when `commit_id` cannot be resolved or objects cannot be read.
    pub fn commit_file_diff(&self, commit_id: &str, path: impl AsRef<Path>) -> GitResult<FileDiff> {
        let (_, _, diff) = self.commit_file_diff_with_texts(commit_id, path)?;
        Ok(diff)
    }

    /// Computes `(old_text, new_text, FileDiff)` for `path` in `commit_id` against its first
    /// parent (or empty tree for root commits).
    ///
    /// # Errors
    /// Fails when `commit_id` cannot be resolved or objects cannot be read.
    pub fn commit_file_diff_with_texts(
        &self,
        commit_id: &str,
        path: impl AsRef<Path>,
    ) -> GitResult<(String, String, FileDiff)> {
        let rel = normalize_rel_path(path.as_ref());
        let repo = self.local();
        let commit = resolve_commit(&repo, commit_id)?;
        let new_tree = commit.tree().map_err(GitError::gix)?;
        let old_tree = match commit.parent_ids().next() {
            Some(parent_id) => Some(
                repo.find_commit(parent_id)
                    .map_err(GitError::gix)?
                    .tree()
                    .map_err(GitError::gix)?,
            ),
            None => None,
        };

        let new_bytes = read_tree_blob(&new_tree, &rel)?;
        let old_bytes = if let Some(tree) = &old_tree {
            if let Some(bytes) = read_tree_blob(tree, &rel)? {
                Some(bytes)
            } else {
                // Check if the path was renamed from another path in this commit.
                let renamed_from = self
                    .commit_files(commit_id)?
                    .into_iter()
                    .find(|c| c.path == rel)
                    .and_then(|c| c.old_path);
                match renamed_from {
                    Some(old_rel) => read_tree_blob(tree, &old_rel)?,
                    None => None,
                }
            }
        } else {
            None
        };

        let old_text = String::from_utf8_lossy(&old_bytes.unwrap_or_default()).into_owned();
        let new_text = String::from_utf8_lossy(&new_bytes.unwrap_or_default()).into_owned();
        let diff = build_file_diff(&old_text, &new_text);
        Ok((old_text, new_text, diff))
    }
}

fn normalize_rel_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn resolve_commit<'a>(repo: &'a gix::Repository, commit_id: &str) -> GitResult<gix::Commit<'a>> {
    let trimmed = commit_id.trim();
    if let Ok(oid) = gix::ObjectId::from_hex(trimmed.as_bytes()) {
        return repo
            .find_commit(oid)
            .map_err(|_| GitError::CommitNotFound(commit_id.to_owned()));
    }
    if trimmed.len() >= 4
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(Some(head_id)) = repo.head().map(|h| h.id().map(gix::Id::detach))
        && let Ok(walk) = repo.rev_walk([head_id]).all()
    {
        for info in walk.flatten() {
            if info.id.to_string().starts_with(trimmed)
                && let Ok(commit) = repo.find_commit(info.id)
            {
                return Ok(commit);
            }
        }
    }
    Err(GitError::CommitNotFound(commit_id.to_owned()))
}

fn read_tree_blob(tree: &gix::Tree<'_>, rel: &str) -> GitResult<Option<Vec<u8>>> {
    let Some(entry) = tree.lookup_entry_by_path(rel).map_err(GitError::gix)? else {
        return Ok(None);
    };
    if !entry.mode().is_blob() {
        return Ok(None);
    }
    let obj = entry.object().map_err(GitError::gix)?;
    Ok(Some(obj.data.clone()))
}

fn collect_refs_by_commit(
    repo: &gix::Repository,
) -> GitResult<HashMap<gix::ObjectId, Vec<String>>> {
    let mut map: HashMap<gix::ObjectId, Vec<String>> = HashMap::new();
    let refs = repo.references().map_err(GitError::gix)?;
    let iter = refs.all().map_err(GitError::gix)?;
    for reference in iter.flatten() {
        let name = reference.name();
        let full = name.as_bstr().to_str_lossy();
        let label = if let Some(branch) = full.strip_prefix("refs/heads/") {
            branch.to_owned()
        } else if let Some(remote) = full.strip_prefix("refs/remotes/") {
            if remote.ends_with("/HEAD") {
                continue;
            }
            remote.to_owned()
        } else if let Some(tag) = full.strip_prefix("refs/tags/") {
            format!("tag: {tag}")
        } else {
            continue;
        };
        if let Ok(target) = reference.into_fully_peeled_id() {
            map.entry(target.detach()).or_default().push(label);
        }
    }
    for labels in map.values_mut() {
        labels.sort();
    }
    Ok(map)
}
