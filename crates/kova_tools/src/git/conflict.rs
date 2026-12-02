//! 3-way merge conflict parser, stage loader, and headless resolution model.

use std::ops::Range;
use std::path::Path;

use super::commit::{as_bstr, write_atomic};
use super::diff::build_file_diff;
use super::repo::GitRepository;
use super::{GitError, GitResult};

/// One conflict marker region (`<<<<<<<` .. `>>>>>>>`) parsed from working-tree text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictBlock {
    /// 0-based line range covering `<<<<<<<` through `>>>>>>>` inclusive.
    pub marker_line_range: Range<usize>,
    /// Label following `<<<<<<<` (typically `HEAD` or current branch name).
    pub ours_label: String,
    /// Optional label following `|||||||` (`diff3` conflict style).
    pub base_label: Option<String>,
    /// Label following `>>>>>>>` (typically merged branch or commit).
    pub theirs_label: String,
    /// Content from the `ours` (`Yours`) section, without trailing marker newline.
    pub ours: String,
    /// Optional common-ancestor content from the `diff3` `|||||||` section.
    pub base: Option<String>,
    /// Content from the `theirs` (`Theirs`) section.
    pub theirs: String,
}

/// Stage blobs (`1`: base, `2`: ours, `3`: theirs) plus working-tree text for a conflicted path.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConflictStages {
    /// Common ancestor (`Stage::Base`, stage 1), if present in the index.
    pub base: Option<String>,
    /// Local / current branch (`Stage::Ours`, stage 2), if present in the index.
    pub ours: Option<String>,
    /// Incoming / merged branch (`Stage::Theirs`, stage 3), if present in the index.
    pub theirs: Option<String>,
    /// Working-tree file content (typically containing Git conflict markers).
    pub worktree: String,
}

/// Resolution choice applied to a single [`MergeHunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConflictChoice {
    /// Conflict has not been resolved yet.
    Unresolved,
    /// Accepted the local (`Yours`) side.
    Yours,
    /// Accepted the incoming (`Theirs`) side.
    Theirs,
    /// Accepted both `Yours` followed by `Theirs`.
    Both,
    /// Replaced with custom user-edited text.
    Custom,
}

/// One conflict hunk in a 3-way merge session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeHunk {
    /// 0-based conflict identifier.
    pub id: usize,
    /// Display label for the local (`Yours`) side.
    pub yours_label: String,
    /// Display label for the incoming (`Theirs`) side.
    pub theirs_label: String,
    /// Local (`Yours`) text for this conflict region.
    pub yours: String,
    /// Optional common-ancestor (`Base`) text for this conflict region.
    pub base: Option<String>,
    /// Incoming (`Theirs`) text for this conflict region.
    pub theirs: String,
    /// Active resolution choice.
    pub choice: ConflictChoice,
    /// Current result text emitted by [`MergeModel::build_result`].
    pub resolved_text: String,
    /// 0-based line range of this conflict in [`MergeModel::yours_text`].
    pub yours_line_range: Range<usize>,
    /// 0-based line range of this conflict in [`MergeModel::theirs_text`].
    pub theirs_line_range: Range<usize>,
}

/// One line in the assembled `Result` pane, tagged with its owning hunk when inside a conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResultLine {
    /// Line text without trailing newline.
    pub text: String,
    /// Owning conflict hunk id when this line belongs to a conflict region.
    pub hunk_id: Option<usize>,
    /// Resolution state of `hunk_id` (if `Some`).
    pub choice: Option<ConflictChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MergeSegment {
    Common(String),
    Conflict(usize),
}

/// Headless 3-way merge state machine (`Yours | Result | Theirs`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MergeModel {
    segments: Vec<MergeSegment>,
    hunks: Vec<MergeHunk>,
    yours_text: String,
    base_text: Option<String>,
    theirs_text: String,
    eol: &'static str,
}

impl MergeModel {
    /// Builds a [`MergeModel`] from [`ConflictStages`], parsing working-tree conflict markers
    /// first and falling back to diffing `ours` vs `theirs` when no markers exist.
    #[must_use]
    pub fn from_stages(stages: &ConflictStages) -> Self {
        let eol = detect_eol(&stages.worktree);
        let blocks = parse_conflicts(&stages.worktree);
        if !blocks.is_empty() {
            return Self::from_blocks(&stages.worktree, &blocks, stages, eol);
        }

        if let (Some(ours), Some(theirs)) = (&stages.ours, &stages.theirs) {
            return Self::from_stage_diff(ours, stages.base.as_deref(), theirs, eol);
        }

        Self {
            segments: if stages.worktree.is_empty() {
                Vec::new()
            } else {
                vec![MergeSegment::Common(stages.worktree.clone())]
            },
            hunks: Vec::new(),
            yours_text: stages
                .ours
                .clone()
                .unwrap_or_else(|| stages.worktree.clone()),
            base_text: stages.base.clone(),
            theirs_text: stages
                .theirs
                .clone()
                .unwrap_or_else(|| stages.worktree.clone()),
            eol,
        }
    }

    /// Builds a [`MergeModel`] directly from working-tree text containing conflict markers.
    #[must_use]
    pub fn from_worktree(worktree: &str) -> Self {
        Self::from_stages(&ConflictStages {
            base: None,
            ours: None,
            theirs: None,
            worktree: worktree.to_owned(),
        })
    }

    fn from_blocks(
        worktree: &str,
        blocks: &[ConflictBlock],
        stages: &ConflictStages,
        eol: &'static str,
    ) -> Self {
        let lines = split_lines_keeping_endings(worktree);
        let mut segments = Vec::new();
        let mut hunks = Vec::with_capacity(blocks.len());
        let mut reconstructed_yours = String::new();
        let mut reconstructed_theirs = String::new();
        let mut cursor_line = 0_usize;
        let mut yours_line = 0_usize;
        let mut theirs_line = 0_usize;

        for (id, block) in blocks.iter().enumerate() {
            let start = block.marker_line_range.start.min(lines.len());
            let end = block.marker_line_range.end.clamp(start, lines.len());

            if cursor_line < start {
                let common: String = lines[cursor_line..start].concat();
                let common_lines = start - cursor_line;
                yours_line += common_lines;
                theirs_line += common_lines;
                reconstructed_yours.push_str(&common);
                reconstructed_theirs.push_str(&common);
                segments.push(MergeSegment::Common(common));
            }

            let raw_marker: String = lines[start..end].concat();
            let yours_count = count_lines(&block.ours);
            let theirs_count = count_lines(&block.theirs);

            append_section(&mut reconstructed_yours, &block.ours, eol);
            append_section(&mut reconstructed_theirs, &block.theirs, eol);

            hunks.push(MergeHunk {
                id,
                yours_label: block.ours_label.clone(),
                theirs_label: block.theirs_label.clone(),
                yours: block.ours.clone(),
                base: block.base.clone(),
                theirs: block.theirs.clone(),
                choice: ConflictChoice::Unresolved,
                resolved_text: raw_marker,
                yours_line_range: yours_line..(yours_line + yours_count),
                theirs_line_range: theirs_line..(theirs_line + theirs_count),
            });
            segments.push(MergeSegment::Conflict(id));

            yours_line += yours_count;
            theirs_line += theirs_count;
            cursor_line = end;
        }

        if cursor_line < lines.len() {
            let tail: String = lines[cursor_line..].concat();
            reconstructed_yours.push_str(&tail);
            reconstructed_theirs.push_str(&tail);
            segments.push(MergeSegment::Common(tail));
        }

        Self {
            segments,
            hunks,
            yours_text: stages.ours.clone().unwrap_or(reconstructed_yours),
            base_text: stages.base.clone(),
            theirs_text: stages.theirs.clone().unwrap_or(reconstructed_theirs),
            eol,
        }
    }

    fn from_stage_diff(ours: &str, base: Option<&str>, theirs: &str, eol: &'static str) -> Self {
        let diff = build_file_diff(ours, theirs);
        if diff.hunks.is_empty() {
            return Self {
                segments: if ours.is_empty() {
                    Vec::new()
                } else {
                    vec![MergeSegment::Common(ours.to_owned())]
                },
                hunks: Vec::new(),
                yours_text: ours.to_owned(),
                base_text: base.map(str::to_owned),
                theirs_text: theirs.to_owned(),
                eol,
            };
        }

        let ours_lines = split_lines_keeping_endings(ours);
        let theirs_lines = split_lines_keeping_endings(theirs);
        let mut segments = Vec::new();
        let mut hunks = Vec::with_capacity(diff.hunks.len());
        let mut cursor = 0_usize;

        for (id, hunk) in diff.hunks.iter().enumerate() {
            let o_start = hunk.old_range.start.min(ours_lines.len());
            let o_end = hunk.old_range.end.clamp(o_start, ours_lines.len());
            let t_start = hunk.new_range.start.min(theirs_lines.len());
            let t_end = hunk.new_range.end.clamp(t_start, theirs_lines.len());

            if cursor < o_start {
                segments.push(MergeSegment::Common(ours_lines[cursor..o_start].concat()));
            }
            let yours_slice = trim_single_trailing_eol(&ours_lines[o_start..o_end].concat());
            let theirs_slice = trim_single_trailing_eol(&theirs_lines[t_start..t_end].concat());
            let marker = format!(
                "<<<<<<< Yours{eol}{yours_slice}{eol}======={eol}{theirs_slice}{eol}>>>>>>> Theirs{eol}"
            );
            hunks.push(MergeHunk {
                id,
                yours_label: "Yours".to_owned(),
                theirs_label: "Theirs".to_owned(),
                yours: yours_slice,
                base: None,
                theirs: theirs_slice,
                choice: ConflictChoice::Unresolved,
                resolved_text: marker,
                yours_line_range: o_start..o_end,
                theirs_line_range: t_start..t_end,
            });
            segments.push(MergeSegment::Conflict(id));
            cursor = o_end;
        }
        if cursor < ours_lines.len() {
            segments.push(MergeSegment::Common(ours_lines[cursor..].concat()));
        }

        Self {
            segments,
            hunks,
            yours_text: ours.to_owned(),
            base_text: base.map(str::to_owned),
            theirs_text: theirs.to_owned(),
            eol,
        }
    }

    /// All conflict hunks in document order.
    #[must_use]
    pub fn hunks(&self) -> &[MergeHunk] {
        &self.hunks
    }

    /// Looks up a conflict hunk by `id`.
    #[must_use]
    pub fn hunk(&self, id: usize) -> Option<&MergeHunk> {
        self.hunks.get(id)
    }

    /// Full text of the local (`Yours`) side.
    #[must_use]
    pub fn yours_text(&self) -> &str {
        &self.yours_text
    }

    /// Full text of the incoming (`Theirs`) side.
    #[must_use]
    pub fn theirs_text(&self) -> &str {
        &self.theirs_text
    }

    /// Optional common-ancestor (`Base`) text.
    #[must_use]
    pub fn base_text(&self) -> Option<&str> {
        self.base_text.as_deref()
    }

    /// Number of conflicts that still have [`ConflictChoice::Unresolved`].
    #[must_use]
    pub fn unresolved_count(&self) -> usize {
        self.hunks
            .iter()
            .filter(|h| h.choice == ConflictChoice::Unresolved)
            .count()
    }

    /// Returns `true` when every conflict has been resolved.
    #[must_use]
    pub fn is_resolved(&self) -> bool {
        self.unresolved_count() == 0
    }

    /// Resolves conflict `id` by accepting the `Yours` section.
    pub fn accept_yours(&mut self, id: usize) -> bool {
        let eol = self.eol;
        let Some(hunk) = self.hunks.get_mut(id) else {
            return false;
        };
        hunk.choice = ConflictChoice::Yours;
        hunk.resolved_text = with_trailing_eol_if_non_empty(&hunk.yours, eol);
        true
    }

    /// Resolves conflict `id` by accepting the `Theirs` section.
    pub fn accept_theirs(&mut self, id: usize) -> bool {
        let eol = self.eol;
        let Some(hunk) = self.hunks.get_mut(id) else {
            return false;
        };
        hunk.choice = ConflictChoice::Theirs;
        hunk.resolved_text = with_trailing_eol_if_non_empty(&hunk.theirs, eol);
        true
    }

    /// Resolves conflict `id` by accepting `Yours` followed by `Theirs`.
    pub fn accept_both(&mut self, id: usize) -> bool {
        let eol = self.eol;
        let Some(hunk) = self.hunks.get_mut(id) else {
            return false;
        };
        hunk.choice = ConflictChoice::Both;
        let mut combined = with_trailing_eol_if_non_empty(&hunk.yours, eol);
        combined.push_str(&with_trailing_eol_if_non_empty(&hunk.theirs, eol));
        hunk.resolved_text = combined;
        true
    }

    /// Resolves conflict `id` with arbitrary custom text.
    pub fn set_custom_text(&mut self, id: usize, text: impl Into<String>) -> bool {
        let eol = self.eol;
        let Some(hunk) = self.hunks.get_mut(id) else {
            return false;
        };
        let text = text.into();
        hunk.choice = ConflictChoice::Custom;
        hunk.resolved_text = with_trailing_eol_if_non_empty(&text, eol);
        true
    }

    /// Applies `choice` (`Yours`, `Theirs`, or `Both`) to every conflict hunk.
    pub fn accept_all(&mut self, choice: ConflictChoice) {
        for id in 0..self.hunks.len() {
            match choice {
                ConflictChoice::Yours => {
                    self.accept_yours(id);
                }
                ConflictChoice::Theirs => {
                    self.accept_theirs(id);
                }
                ConflictChoice::Both => {
                    self.accept_both(id);
                }
                ConflictChoice::Unresolved | ConflictChoice::Custom => {}
            }
        }
    }

    /// Assembles the full merged text from common segments and each hunk's `resolved_text`.
    #[must_use]
    pub fn build_result(&self) -> String {
        let mut out = String::new();
        for segment in &self.segments {
            match segment {
                MergeSegment::Common(text) => out.push_str(text),
                MergeSegment::Conflict(id) => {
                    if let Some(hunk) = self.hunks.get(*id) {
                        if !out.is_empty() && !out.ends_with('\n') && !hunk.resolved_text.is_empty()
                        {
                            out.push_str(self.eol);
                        }
                        out.push_str(&hunk.resolved_text);
                    }
                }
            }
        }
        out
    }

    /// Returns the assembled result split into lines, with each line tagged by its conflict hunk.
    #[must_use]
    pub fn result_lines(&self) -> Vec<MergeResultLine> {
        let mut lines = Vec::new();
        for segment in &self.segments {
            match segment {
                MergeSegment::Common(text) => {
                    for line in text.lines() {
                        lines.push(MergeResultLine {
                            text: line.to_owned(),
                            hunk_id: None,
                            choice: None,
                        });
                    }
                }
                MergeSegment::Conflict(id) => {
                    if let Some(hunk) = self.hunks.get(*id) {
                        if hunk.resolved_text.is_empty() {
                            lines.push(MergeResultLine {
                                text: String::new(),
                                hunk_id: Some(*id),
                                choice: Some(hunk.choice),
                            });
                        } else {
                            for line in hunk.resolved_text.lines() {
                                lines.push(MergeResultLine {
                                    text: line.to_owned(),
                                    hunk_id: Some(*id),
                                    choice: Some(hunk.choice),
                                });
                            }
                        }
                    }
                }
            }
        }
        lines
    }
}

/// Parses standard (`<<<<<<<` / `=======` / `>>>>>>>`) and `diff3`
/// (`<<<<<<<` / `|||||||` / `=======` / `>>>>>>>`) conflict markers from `text`.
#[must_use]
pub fn parse_conflicts(text: &str) -> Vec<ConflictBlock> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Ours,
        Base,
        Theirs,
    }

    struct OpenBlock {
        start_line: usize,
        ours_label: String,
        base_label: Option<String>,
        section: Section,
        ours_lines: Vec<String>,
        base_lines: Vec<String>,
        theirs_lines: Vec<String>,
    }

    let mut blocks = Vec::new();
    let mut open: Option<OpenBlock> = None;

    for (line_idx, raw_line) in text.lines().enumerate() {
        if let Some(rest) = raw_line.strip_prefix("<<<<<<<") {
            open = Some(OpenBlock {
                start_line: line_idx,
                ours_label: rest.trim().to_owned(),
                base_label: None,
                section: Section::Ours,
                ours_lines: Vec::new(),
                base_lines: Vec::new(),
                theirs_lines: Vec::new(),
            });
            continue;
        }

        let Some(current) = open.as_mut() else {
            continue;
        };

        if let Some(rest) = raw_line.strip_prefix("|||||||")
            && current.section == Section::Ours
        {
            current.base_label = Some(rest.trim().to_owned());
            current.section = Section::Base;
            continue;
        }

        if raw_line.starts_with("=======") && current.section != Section::Theirs {
            current.section = Section::Theirs;
            continue;
        }

        if let Some(rest) = raw_line.strip_prefix(">>>>>>>") {
            let finished = open.take();
            if let Some(block) = finished {
                let has_base = block.base_label.is_some();
                blocks.push(ConflictBlock {
                    marker_line_range: block.start_line..(line_idx + 1),
                    ours_label: block.ours_label,
                    base_label: block.base_label,
                    theirs_label: rest.trim().to_owned(),
                    ours: block.ours_lines.join("\n"),
                    base: has_base.then(|| block.base_lines.join("\n")),
                    theirs: block.theirs_lines.join("\n"),
                });
            }
            continue;
        }

        match current.section {
            Section::Ours => current.ours_lines.push(raw_line.to_owned()),
            Section::Base => current.base_lines.push(raw_line.to_owned()),
            Section::Theirs => current.theirs_lines.push(raw_line.to_owned()),
        }
    }

    blocks
}

impl GitRepository {
    /// Reads the unmerged index stages (`1`: base, `2`: ours, `3`: theirs) and working-tree
    /// text for `path`. Falls back to reconstructing `ours`/`base`/`theirs` from working-tree
    /// conflict markers when index conflict stages are absent.
    ///
    /// # Errors
    /// Fails when `path` is invalid or objects/files cannot be read.
    pub fn conflict_stages(&self, path: impl AsRef<Path>) -> GitResult<ConflictStages> {
        let relative = self.relative_path(path)?;
        let repo = self.local();
        let index = repo.index_or_empty().map_err(GitError::gix)?;
        let target = as_bstr(&relative);

        let mut base = None;
        let mut ours = None;
        let mut theirs = None;

        for entry in index.entries() {
            if entry.path(&index) != target {
                continue;
            }
            let stage = entry.stage_raw();
            if !(1..=3).contains(&stage) {
                continue;
            }
            let blob = repo.find_blob(entry.id).map_err(GitError::gix)?;
            let text = String::from_utf8_lossy(&blob.data).into_owned();
            match stage {
                1 => base = Some(text),
                2 => ours = Some(text),
                3 => theirs = Some(text),
                _ => {}
            }
        }

        let worktree = String::from_utf8_lossy(&self.worktree_contents(&relative)?).into_owned();
        if (ours.is_none() || theirs.is_none()) && !worktree.is_empty() {
            let model = MergeModel::from_worktree(&worktree);
            if !model.hunks().is_empty() {
                if ours.is_none() {
                    ours = Some(model.yours_text().to_owned());
                }
                if theirs.is_none() {
                    theirs = Some(model.theirs_text().to_owned());
                }
            }
        }

        Ok(ConflictStages {
            base,
            ours,
            theirs,
            worktree,
        })
    }

    /// Writes `resolved_text` atomically to `path` and stages it (`git add <path>`),
    /// clearing higher conflict stages (`1`..`3`) from the Git index.
    ///
    /// # Errors
    /// Fails when `path` is invalid, writing to disk fails, or the index cannot be updated.
    pub fn mark_resolved(&self, path: impl AsRef<Path>, resolved_text: &str) -> GitResult<()> {
        let relative = self.relative_path(path)?;
        let absolute = self.absolute_path(&relative);
        write_atomic(&absolute, resolved_text.as_bytes())?;
        self.stage(&relative)
    }
}

fn detect_eol(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn split_lines_keeping_endings(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0;
    for (idx, ch) in text.char_indices() {
        if ch == '\n' {
            out.push(&text[start..=idx]);
            start = idx + 1;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.lines().count()
    }
}

fn append_section(dst: &mut String, section: &str, eol: &str) {
    if section.is_empty() {
        return;
    }
    if !dst.is_empty() && !dst.ends_with('\n') {
        dst.push_str(eol);
    }
    dst.push_str(section);
    if !section.ends_with('\n') {
        dst.push_str(eol);
    }
}

fn with_trailing_eol_if_non_empty(text: &str, eol: &str) -> String {
    if text.is_empty() {
        String::new()
    } else if text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}{eol}")
    }
}

fn trim_single_trailing_eol(text: &str) -> String {
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_diff3_conflicts() {
        let text = "\
header
<<<<<<< HEAD
let x = 1;
||||||| base
let x = 0;
=======
let x = 2;
>>>>>>> feature
middle
<<<<<<< HEAD
=======
added();
>>>>>>> feature
footer
";
        let blocks = parse_conflicts(text);
        assert_eq!(blocks.len(), 2);

        assert_eq!(blocks[0].marker_line_range, 1..8);
        assert_eq!(blocks[0].ours_label, "HEAD");
        assert_eq!(blocks[0].base_label.as_deref(), Some("base"));
        assert_eq!(blocks[0].theirs_label, "feature");
        assert_eq!(blocks[0].ours, "let x = 1;");
        assert_eq!(blocks[0].base.as_deref(), Some("let x = 0;"));
        assert_eq!(blocks[0].theirs, "let x = 2;");

        assert_eq!(blocks[1].marker_line_range, 9..13);
        assert_eq!(blocks[1].base, None);
        assert_eq!(blocks[1].ours, "");
        assert_eq!(blocks[1].theirs, "added();");
    }

    #[test]
    fn merge_model_resolves_individual_and_all_hunks() {
        let worktree = "\
top
<<<<<<< ours
a = 1
=======
a = 2
>>>>>>> theirs
mid
<<<<<<< ours
b = 1
=======
b = 2
>>>>>>> theirs
bottom
";
        let mut model = MergeModel::from_worktree(worktree);
        assert_eq!(model.hunks().len(), 2);
        assert_eq!(model.unresolved_count(), 2);
        assert!(!model.is_resolved());

        assert!(model.accept_yours(0));
        assert_eq!(model.unresolved_count(), 1);
        assert!(model.accept_both(1));
        assert_eq!(model.unresolved_count(), 0);
        assert!(model.is_resolved());

        assert_eq!(
            model.build_result(),
            "top\na = 1\nmid\nb = 1\nb = 2\nbottom\n"
        );

        assert!(model.set_custom_text(0, "a = 42"));
        assert_eq!(
            model.build_result(),
            "top\na = 42\nmid\nb = 1\nb = 2\nbottom\n"
        );

        model.accept_all(ConflictChoice::Theirs);
        assert_eq!(model.build_result(), "top\na = 2\nmid\nb = 2\nbottom\n");
    }
}
