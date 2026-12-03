//! Line diff (Myers) of a live buffer against its `HEAD` version, as gutter hunks and
//! unified preview lines.
//!
//! The functions here are pure and allocation-light: they work on `&str` slices and are
//! fast enough to run on every edit from a background thread.

use std::collections::HashMap;
use std::ops::Range;

/// Upper bound on the edit distance explored by Myers; beyond it the changed middle
/// section is reported as one modified block (keeps memory at `O(MAX_EDIT_DISTANCE²)`).
const MAX_EDIT_DISTANCE: usize = 1024;

/// Kind of change shown on the editor gutter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineChangeKind {
    /// Lines that do not exist in `HEAD` (green bar).
    Added,
    /// Lines that replace different `HEAD` lines (blue bar).
    Modified,
    /// `HEAD` lines removed before `start_line` (red marker, no buffer lines).
    Deleted,
}

/// One contiguous gutter change, in 0-based buffer line coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GutterHunk {
    /// Kind of change.
    pub kind: LineChangeKind,
    /// First affected buffer line; for [`LineChangeKind::Deleted`] the line the removal
    /// happened before (may equal the buffer line count for a removal at the end).
    pub start_line: usize,
    /// Number of buffer lines covered (`0` for [`LineChangeKind::Deleted`]).
    pub line_count: usize,
    /// First affected `HEAD` line.
    pub base_start: usize,
    /// Number of `HEAD` lines removed or replaced.
    pub base_count: usize,
}

impl GutterHunk {
    /// Returns `true` when buffer line `line` is painted by this hunk (a deleted marker
    /// is attributed to the line it sits on top of).
    #[must_use]
    pub const fn covers(&self, line: usize) -> bool {
        match self.kind {
            LineChangeKind::Deleted => line == self.start_line,
            LineChangeKind::Added | LineChangeKind::Modified => {
                line >= self.start_line && line < self.start_line + self.line_count
            }
        }
    }
}

/// Kind of a unified diff preview line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffLineKind {
    /// Unchanged line.
    Context,
    /// Line present only in the new text.
    Added,
    /// Line present only in the old text.
    Removed,
}

/// One line of a unified diff preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    /// Kind of line.
    pub kind: DiffLineKind,
    /// Line text without its terminator.
    pub text: String,
}

/// Revision pair targeted by a diff view or patch operation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DiffTarget {
    /// `HEAD` commit against the working-tree file.
    HeadVsWorktree,
    /// An arbitrary commit's file against the working-tree file.
    RevisionVsWorktree {
        /// Revision name or commit ID.
        revision: String,
    },
    /// Staged index entry against the working-tree file.
    IndexVsWorktree,
    /// `HEAD` commit against the staged index entry.
    HeadVsIndex,
    /// A commit against its first parent (or empty tree for root commits).
    CommitVsParent {
        /// Full hexadecimal commit id.
        commit_id: String,
        /// Repository-relative path.
        path: String,
    },
}

/// Byte range within a line indicating whether characters changed in an intraline diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntralineSpan {
    /// Byte range inside the line's UTF-8 string.
    pub range: Range<usize>,
    /// `true` when this token/slice differs from the paired line.
    pub changed: bool,
}

/// One contiguous changed hunk between `old` and `new`, in 0-based line coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    /// 0-based index of this hunk within [`FileDiff::hunks`].
    pub index: usize,
    /// Kind of change (`Added`, `Modified`, or `Deleted`).
    pub kind: LineChangeKind,
    /// 0-based line range in the `old` text (`start..end`).
    pub old_range: Range<usize>,
    /// 0-based line range in the `new` text (`start..end`).
    pub new_range: Range<usize>,
    /// First row index belonging to this hunk in [`FileDiff::side_by_side_rows`].
    pub side_by_side_start_row: usize,
    /// Number of rows belonging to this hunk in [`FileDiff::side_by_side_rows`].
    pub side_by_side_row_count: usize,
    /// First row index belonging to this hunk in [`FileDiff::unified_rows`].
    pub unified_start_row: usize,
    /// Number of rows belonging to this hunk in [`FileDiff::unified_rows`].
    pub unified_row_count: usize,
}

/// One row of a full unified diff with line coordinates and intraline spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedDiffRow {
    /// Kind of line (`Context`, `Added`, or `Removed`).
    pub kind: DiffLineKind,
    /// Line text without its terminator.
    pub text: String,
    /// 0-based line index in `old`, when present on the old side.
    pub old_line: Option<usize>,
    /// 0-based line index in `new`, when present on the new side.
    pub new_line: Option<usize>,
    /// Hunk index when `kind != DiffLineKind::Context`.
    pub hunk_idx: Option<usize>,
    /// Intraline spans highlighting token-level edits on paired modified lines.
    pub intraline: Vec<IntralineSpan>,
}

/// One side (left or right) of a [`SideBySideRow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideBySideCell {
    /// 0-based line index in that side's document.
    pub line_number: usize,
    /// Line text without its terminator.
    pub text: String,
    /// Intraline spans highlighting token-level edits on paired modified lines.
    pub intraline: Vec<IntralineSpan>,
}

/// One aligned row in a side-by-side diff view, with `None` filler on the shorter side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideBySideRow {
    /// Left (`old`) cell, or `None` when paired with an added line.
    pub left: Option<SideBySideCell>,
    /// Right (`new`) cell, or `None` when paired with a removed line.
    pub right: Option<SideBySideCell>,
    /// Kind of change for this row (`None` for unchanged context rows).
    pub change: Option<LineChangeKind>,
    /// Index into [`FileDiff::hunks`] when this row belongs to a changed hunk.
    pub hunk_idx: Option<usize>,
}

/// Complete headless diff model for a pair of texts (`old` → `new`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileDiff {
    /// Contiguous changed hunks in document order.
    pub hunks: Vec<DiffHunk>,
    /// Full unified rows (context + removed + added) with line numbers and intraline spans.
    pub unified_rows: Vec<UnifiedDiffRow>,
    /// Full aligned side-by-side rows with filler cells on the shorter side.
    pub side_by_side_rows: Vec<SideBySideRow>,
    /// Total line count of `old`.
    pub old_line_count: usize,
    /// Total line count of `new`.
    pub new_line_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal,
    Delete,
    Insert,
}

/// Splits text into lines the way the editor numbers them (no terminators, `\r` stripped).
fn split_lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}

/// Computes gutter hunks for `new` (the live buffer) against `old` (the `HEAD` blob).
#[must_use]
pub fn gutter_hunks(old: &str, new: &str) -> Vec<GutterHunk> {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = line_ops(&old_lines, &new_lines);

    let mut hunks = Vec::new();
    let (mut old_pos, mut new_pos) = (0_usize, 0_usize);
    let mut idx = 0;
    while idx < ops.len() {
        if ops[idx] == Op::Equal {
            old_pos += 1;
            new_pos += 1;
            idx += 1;
            continue;
        }
        let (base_start, start_line) = (old_pos, new_pos);
        let (mut removed, mut added) = (0, 0);
        while idx < ops.len() && ops[idx] != Op::Equal {
            if ops[idx] == Op::Delete {
                removed += 1;
            } else {
                added += 1;
            }
            idx += 1;
        }
        old_pos += removed;
        new_pos += added;
        let kind = match (removed, added) {
            (0, _) => LineChangeKind::Added,
            (_, 0) => LineChangeKind::Deleted,
            _ => LineChangeKind::Modified,
        };
        hunks.push(GutterHunk {
            kind,
            start_line,
            line_count: added,
            base_start,
            base_count: removed,
        });
    }
    hunks
}

/// Builds a full unified preview (every line, with context) of `old` → `new`.
#[must_use]
pub fn unified_lines(old: &str, new: &str) -> Vec<DiffLine> {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = line_ops(&old_lines, &new_lines);
    let (mut oi, mut ni) = (0, 0);
    ops.iter()
        .map(|op| {
            let (kind, text) = match op {
                Op::Equal => {
                    oi += 1;
                    ni += 1;
                    (DiffLineKind::Context, new_lines[ni - 1])
                }
                Op::Delete => {
                    oi += 1;
                    (DiffLineKind::Removed, old_lines[oi - 1])
                }
                Op::Insert => {
                    ni += 1;
                    (DiffLineKind::Added, new_lines[ni - 1])
                }
            };
            DiffLine {
                kind,
                text: text.to_owned(),
            }
        })
        .collect()
}

/// Computes token-level intraline edit spans for a paired old/new line.
///
/// The returned spans partition `0..old_line.len()` and `0..new_line.len()` contiguously
/// without gaps or overlaps.
#[must_use]
pub fn intraline_diff(old_line: &str, new_line: &str) -> (Vec<IntralineSpan>, Vec<IntralineSpan>) {
    if old_line == new_line {
        let old_spans = if old_line.is_empty() {
            Vec::new()
        } else {
            vec![IntralineSpan {
                range: 0..old_line.len(),
                changed: false,
            }]
        };
        let new_spans = if new_line.is_empty() {
            Vec::new()
        } else {
            vec![IntralineSpan {
                range: 0..new_line.len(),
                changed: false,
            }]
        };
        return (old_spans, new_spans);
    }
    if old_line.is_empty() {
        return (
            Vec::new(),
            vec![IntralineSpan {
                range: 0..new_line.len(),
                changed: true,
            }],
        );
    }
    if new_line.is_empty() {
        return (
            vec![IntralineSpan {
                range: 0..old_line.len(),
                changed: true,
            }],
            Vec::new(),
        );
    }

    let old_tokens = tokenize_intraline(old_line);
    let new_tokens = tokenize_intraline(new_line);
    let old_slices: Vec<&str> = old_tokens.iter().map(|(_, s)| *s).collect();
    let new_slices: Vec<&str> = new_tokens.iter().map(|(_, s)| *s).collect();
    let ops = line_ops(&old_slices, &new_slices);

    let mut old_spans: Vec<IntralineSpan> = Vec::new();
    let mut new_spans: Vec<IntralineSpan> = Vec::new();
    let (mut oi, mut ni) = (0_usize, 0_usize);
    for op in ops {
        match op {
            Op::Equal => {
                if let Some((range, _)) = old_tokens.get(oi) {
                    push_span(&mut old_spans, range.clone(), false);
                    oi += 1;
                }
                if let Some((range, _)) = new_tokens.get(ni) {
                    push_span(&mut new_spans, range.clone(), false);
                    ni += 1;
                }
            }
            Op::Delete => {
                if let Some((range, _)) = old_tokens.get(oi) {
                    push_span(&mut old_spans, range.clone(), true);
                    oi += 1;
                }
            }
            Op::Insert => {
                if let Some((range, _)) = new_tokens.get(ni) {
                    push_span(&mut new_spans, range.clone(), true);
                    ni += 1;
                }
            }
        }
    }
    (old_spans, new_spans)
}

fn push_span(spans: &mut Vec<IntralineSpan>, range: Range<usize>, changed: bool) {
    if range.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.changed == changed
        && last.range.end == range.start
    {
        last.range.end = range.end;
        return;
    }
    spans.push(IntralineSpan { range, changed });
}

fn tokenize_intraline(line: &str) -> Vec<(Range<usize>, &str)> {
    let mut tokens = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some(&(start, ch)) = chars.peek() {
        if ch.is_alphanumeric() || ch == '_' {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next_ch)) = chars.peek() {
                if next_ch.is_alphanumeric() || next_ch == '_' {
                    end = idx + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push((start..end, &line[start..end]));
        } else if ch.is_whitespace() {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next_ch)) = chars.peek() {
                if next_ch.is_whitespace() {
                    end = idx + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push((start..end, &line[start..end]));
        } else {
            let end = start + ch.len_utf8();
            chars.next();
            tokens.push((start..end, &line[start..end]));
        }
    }
    tokens
}

/// Builds a complete [`FileDiff`] (hunks, unified rows, aligned side-by-side rows, and
/// intraline spans) comparing `old` against `new`.
#[must_use]
pub fn build_file_diff(old: &str, new: &str) -> FileDiff {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = line_ops(&old_lines, &new_lines);

    let mut hunks = Vec::new();
    let mut unified_rows = Vec::new();
    let mut side_by_side_rows = Vec::new();

    let (mut old_pos, mut new_pos) = (0_usize, 0_usize);
    let mut idx = 0_usize;
    while idx < ops.len() {
        if ops[idx] == Op::Equal {
            let old_text = old_lines[old_pos];
            let new_text = new_lines[new_pos];
            unified_rows.push(UnifiedDiffRow {
                kind: DiffLineKind::Context,
                text: new_text.to_owned(),
                old_line: Some(old_pos),
                new_line: Some(new_pos),
                hunk_idx: None,
                intraline: Vec::new(),
            });
            side_by_side_rows.push(SideBySideRow {
                left: Some(SideBySideCell {
                    line_number: old_pos,
                    text: old_text.to_owned(),
                    intraline: Vec::new(),
                }),
                right: Some(SideBySideCell {
                    line_number: new_pos,
                    text: new_text.to_owned(),
                    intraline: Vec::new(),
                }),
                change: None,
                hunk_idx: None,
            });
            old_pos += 1;
            new_pos += 1;
            idx += 1;
            continue;
        }

        let old_start = old_pos;
        let new_start = new_pos;
        let (mut removed, mut added) = (0_usize, 0_usize);
        while idx < ops.len() && ops[idx] != Op::Equal {
            if ops[idx] == Op::Delete {
                removed += 1;
            } else {
                added += 1;
            }
            idx += 1;
        }
        old_pos += removed;
        new_pos += added;

        let kind = match (removed, added) {
            (0, _) => LineChangeKind::Added,
            (_, 0) => LineChangeKind::Deleted,
            _ => LineChangeKind::Modified,
        };
        push_diff_hunk(
            &old_lines[old_start..old_pos],
            &new_lines[new_start..new_pos],
            old_start,
            new_start,
            kind,
            &mut hunks,
            &mut unified_rows,
            &mut side_by_side_rows,
        );
    }

    FileDiff {
        hunks,
        unified_rows,
        side_by_side_rows,
        old_line_count: old_lines.len(),
        new_line_count: new_lines.len(),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal hunk builder appends to three output buffers simultaneously"
)]
fn push_diff_hunk(
    old_slice: &[&str],
    new_slice: &[&str],
    old_start: usize,
    new_start: usize,
    kind: LineChangeKind,
    hunks: &mut Vec<DiffHunk>,
    unified_rows: &mut Vec<UnifiedDiffRow>,
    side_by_side_rows: &mut Vec<SideBySideRow>,
) {
    let removed = old_slice.len();
    let added = new_slice.len();
    let hunk_idx = hunks.len();
    let unified_start_row = unified_rows.len();
    let side_by_side_start_row = side_by_side_rows.len();

    let pair_count = if removed > 0 && added > 0 && removed.abs_diff(added) <= 8 {
        removed.min(added)
    } else {
        0
    };
    let mut old_intraline = vec![Vec::new(); removed];
    let mut new_intraline = vec![Vec::new(); added];
    for k in 0..pair_count {
        let (o_spans, n_spans) = intraline_diff(old_slice[k], new_slice[k]);
        old_intraline[k] = o_spans;
        new_intraline[k] = n_spans;
    }

    for (r, line) in old_slice.iter().enumerate() {
        unified_rows.push(UnifiedDiffRow {
            kind: DiffLineKind::Removed,
            text: (*line).to_owned(),
            old_line: Some(old_start + r),
            new_line: None,
            hunk_idx: Some(hunk_idx),
            intraline: old_intraline[r].clone(),
        });
    }
    for (a, line) in new_slice.iter().enumerate() {
        unified_rows.push(UnifiedDiffRow {
            kind: DiffLineKind::Added,
            text: (*line).to_owned(),
            old_line: None,
            new_line: Some(new_start + a),
            hunk_idx: Some(hunk_idx),
            intraline: new_intraline[a].clone(),
        });
    }

    let row_pairs = removed.max(added);
    for row in 0..row_pairs {
        let left = (row < removed).then(|| SideBySideCell {
            line_number: old_start + row,
            text: old_slice[row].to_owned(),
            intraline: std::mem::take(&mut old_intraline[row]),
        });
        let right = (row < added).then(|| SideBySideCell {
            line_number: new_start + row,
            text: new_slice[row].to_owned(),
            intraline: std::mem::take(&mut new_intraline[row]),
        });
        side_by_side_rows.push(SideBySideRow {
            left,
            right,
            change: Some(kind),
            hunk_idx: Some(hunk_idx),
        });
    }

    hunks.push(DiffHunk {
        index: hunk_idx,
        kind,
        old_range: old_start..(old_start + removed),
        new_range: new_start..(new_start + added),
        side_by_side_start_row,
        side_by_side_row_count: row_pairs,
        unified_start_row,
        unified_row_count: removed + added,
    });
}

/// Applies or reverts a single [`DiffHunk`] losslessly without touching other hunks.
///
/// - When `reverse` is `false` (staging): starts from `base` and replaces `hunk.old_range`
///   with `target`'s `hunk.new_range`.
/// - When `reverse` is `true` (reverting): starts from `target` and replaces `hunk.new_range`
///   with `base`'s `hunk.old_range`.
#[must_use]
pub fn apply_hunk(base: &str, target: &str, hunk: &DiffHunk, reverse: bool) -> String {
    let base_lines = split_lines_with_endings(base);
    let target_lines = split_lines_with_endings(target);
    let (dst, src, dst_range, src_range) = if reverse {
        (&target_lines, &base_lines, &hunk.new_range, &hunk.old_range)
    } else {
        (&base_lines, &target_lines, &hunk.old_range, &hunk.new_range)
    };

    let dst_start = dst_range.start.min(dst.len());
    let dst_end = dst_range.end.clamp(dst_start, dst.len());
    let src_start = src_range.start.min(src.len());
    let src_end = src_range.end.clamp(src_start, src.len());

    let prefix = &dst[..dst_start];
    let replacement = &src[src_start..src_end];
    let suffix = &dst[dst_end..];

    let eol = if dst.iter().any(|l| l.ends_with("\r\n")) || src.iter().any(|l| l.ends_with("\r\n"))
    {
        "\r\n"
    } else {
        "\n"
    };

    let mut out = String::with_capacity(base.len().max(target.len()));
    for piece in prefix {
        out.push_str(piece);
    }
    if !prefix.is_empty() && !out.ends_with('\n') && (!replacement.is_empty() || !suffix.is_empty())
    {
        out.push_str(eol);
    }
    for piece in replacement {
        out.push_str(piece);
    }
    if !replacement.is_empty() && !out.ends_with('\n') && !suffix.is_empty() {
        out.push_str(eol);
    }
    for piece in suffix {
        out.push_str(piece);
    }
    if dst_end == dst.len()
        && src_end == src.len()
        && replacement.is_empty()
        && let Some(last_src) = src.last()
        && !last_src.ends_with('\n')
    {
        if out.ends_with("\r\n") {
            out.truncate(out.len() - 2);
        } else if out.ends_with('\n') {
            out.truncate(out.len() - 1);
        }
    }
    out
}

fn split_lines_with_endings(text: &str) -> Vec<&str> {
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

/// Maps a buffer line to the `HEAD` line it corresponds to, or `None` when the line is
/// added or modified (uncommitted) according to `hunks`.
#[must_use]
pub fn base_line_for(hunks: &[GutterHunk], line: usize) -> Option<usize> {
    let mut delta: isize = 0;
    for hunk in hunks {
        if hunk.kind != LineChangeKind::Deleted && hunk.covers(line) {
            return None;
        }
        if hunk.start_line + hunk.line_count <= line {
            delta += signed(hunk.base_count) - signed(hunk.line_count);
        } else {
            break;
        }
    }
    usize::try_from(signed(line) + delta).ok()
}

fn signed(value: usize) -> isize {
    isize::try_from(value).unwrap_or(isize::MAX)
}

/// Interns lines to integer ids so Myers compares `u32`s instead of strings.
fn intern<'a>(lines: &[&'a str], table: &mut HashMap<&'a str, u32>) -> Vec<u32> {
    lines
        .iter()
        .map(|line| {
            let next = u32::try_from(table.len()).unwrap_or(u32::MAX);
            *table.entry(line).or_insert(next)
        })
        .collect()
}

/// Returns the edit script turning `old` into `new`, one [`Op`] per line.
fn line_ops(old: &[&str], new: &[&str]) -> Vec<Op> {
    let mut table = HashMap::with_capacity(old.len() + new.len());
    let a = intern(old, &mut table);
    let b = intern(new, &mut table);

    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();

    let mut ops = vec![Op::Equal; prefix];
    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];
    if let Some(mid) = myers(a_mid, b_mid) {
        ops.extend(mid);
    } else {
        ops.extend(std::iter::repeat_n(Op::Delete, a_mid.len()));
        ops.extend(std::iter::repeat_n(Op::Insert, b_mid.len()));
    }
    ops.extend(std::iter::repeat_n(Op::Equal, suffix));
    ops
}

/// Myers O(ND) diff; `None` when the edit distance exceeds [`MAX_EDIT_DISTANCE`].
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    reason = "diagonal indices are bounded by MAX_EDIT_DISTANCE and line counts; names follow the Myers paper"
)]
fn myers(a: &[u32], b: &[u32]) -> Option<Vec<Op>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    if n == 0 || m == 0 {
        let mut ops = vec![Op::Delete; a.len()];
        ops.extend(std::iter::repeat_n(Op::Insert, b.len()));
        return Some(ops);
    }
    let d_max = (a.len() + b.len()).min(MAX_EDIT_DISTANCE) as isize;
    let offset = d_max + 1;
    let mut v = vec![0_isize; (2 * offset + 1) as usize];
    // trace[d] holds V for diagonals -(d+1)..=(d+1) *before* step d.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let at = |k: isize| (k + offset) as usize;

    let mut found = None;
    'outer: for d in 0..=d_max {
        trace.push(v[at(-d - 1)..=at(d + 1)].to_vec());
        let mut k = -d;
        while k <= d {
            let mut x = if k == -d || (k != d && v[at(k - 1)] < v[at(k + 1)]) {
                v[at(k + 1)]
            } else {
                v[at(k - 1)] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[at(k)] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }
    found?;

    let mut rev = Vec::with_capacity(a.len() + b.len());
    let (mut x, mut y) = (n, m);
    for d in (0..trace.len() as isize).rev() {
        let snap = &trace[d as usize];
        let get = |k: isize| snap[(k + d + 1) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && get(k - 1) < get(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = if d == 0 { 0 } else { get(prev_k) };
        let prev_y = if d == 0 { 0 } else { prev_x - prev_k };
        while x > prev_x && y > prev_y {
            rev.push(Op::Equal);
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == prev_x {
                rev.push(Op::Insert);
            } else {
                rev.push(Op::Delete);
            }
        }
        x = prev_x;
        y = prev_y;
    }
    rev.reverse();
    Some(rev)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hunk(kind: LineChangeKind, start: usize, count: usize) -> (LineChangeKind, usize, usize) {
        (kind, start, count)
    }

    fn simple(hunks: &[GutterHunk]) -> Vec<(LineChangeKind, usize, usize)> {
        hunks
            .iter()
            .map(|h| (h.kind, h.start_line, h.line_count))
            .collect()
    }

    #[test]
    fn identical_text_has_no_hunks() {
        assert_eq!(gutter_hunks("a\nb\nc\n", "a\nb\nc\n"), Vec::new());
        assert_eq!(gutter_hunks("", ""), Vec::new());
    }

    #[test]
    fn detects_added_modified_and_deleted_lines() {
        let old = "one\ntwo\nthree\nfour\nfive\n";
        let new = "one\nTWO\nthree\nfive\nsix\nseven\n";
        assert_eq!(
            simple(&gutter_hunks(old, new)),
            vec![
                hunk(LineChangeKind::Modified, 1, 1),
                hunk(LineChangeKind::Deleted, 3, 0),
                hunk(LineChangeKind::Added, 4, 2),
            ]
        );
    }

    #[test]
    fn new_file_is_all_added_and_cleared_file_is_deleted() {
        assert_eq!(
            simple(&gutter_hunks("", "a\nb\n")),
            vec![hunk(LineChangeKind::Added, 0, 2)]
        );
        assert_eq!(
            simple(&gutter_hunks("a\nb\n", "")),
            vec![hunk(LineChangeKind::Deleted, 0, 0)]
        );
    }

    #[test]
    fn unified_preview_interleaves_removed_and_added() {
        let lines = unified_lines("a\nb\nc\n", "a\nB\nc\n");
        let kinds: Vec<_> = lines.iter().map(|l| (l.kind, l.text.as_str())).collect();
        assert_eq!(
            kinds,
            vec![
                (DiffLineKind::Context, "a"),
                (DiffLineKind::Removed, "b"),
                (DiffLineKind::Added, "B"),
                (DiffLineKind::Context, "c"),
            ]
        );
    }

    #[test]
    fn maps_buffer_lines_back_to_head_lines() {
        let old = "a\nb\nc\nd\n";
        let new = "x\na\nB\nd\n";
        let hunks = gutter_hunks(old, new);
        assert_eq!(base_line_for(&hunks, 0), None);
        assert_eq!(base_line_for(&hunks, 1), Some(0));
        assert_eq!(base_line_for(&hunks, 2), None);
        assert_eq!(base_line_for(&hunks, 3), Some(3));
    }

    #[test]
    fn myers_script_reproduces_both_sides() {
        let old: Vec<String> = (0..300).map(|i| format!("l{}", i % 17)).collect();
        let new: Vec<String> = (0..280).map(|i| format!("l{}", (i * 7) % 19)).collect();
        let old_text = old.join("\n");
        let new_text = new.join("\n");
        let preview = unified_lines(&old_text, &new_text);
        let rebuilt_old: Vec<&str> = preview
            .iter()
            .filter(|l| l.kind != DiffLineKind::Added)
            .map(|l| l.text.as_str())
            .collect();
        let rebuilt_new: Vec<&str> = preview
            .iter()
            .filter(|l| l.kind != DiffLineKind::Removed)
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(
            rebuilt_old,
            old.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(
            rebuilt_new,
            new.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[test]
    fn huge_rewrite_falls_back_to_one_modified_block() {
        let old = (0..5000)
            .map(|i| format!("old {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = (0..5000)
            .map(|i| format!("new {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            simple(&gutter_hunks(&old, &new)),
            vec![hunk(LineChangeKind::Modified, 0, 5000)]
        );
    }

    #[test]
    fn intraline_diff_partitions_lines_and_marks_changed_tokens() {
        let old_line = "let total = compute(alpha, 10);";
        let new_line = "let total = compute(beta, 20);";
        let (old_spans, new_spans) = intraline_diff(old_line, new_line);

        let rebuilt_old: String = old_spans
            .iter()
            .map(|s| &old_line[s.range.clone()])
            .collect();
        let rebuilt_new: String = new_spans
            .iter()
            .map(|s| &new_line[s.range.clone()])
            .collect();
        assert_eq!(rebuilt_old, old_line);
        assert_eq!(rebuilt_new, new_line);

        let old_changed: Vec<&str> = old_spans
            .iter()
            .filter(|s| s.changed)
            .map(|s| &old_line[s.range.clone()])
            .collect();
        let new_changed: Vec<&str> = new_spans
            .iter()
            .filter(|s| s.changed)
            .map(|s| &new_line[s.range.clone()])
            .collect();
        assert_eq!(old_changed, vec!["alpha", "10"]);
        assert_eq!(new_changed, vec!["beta", "20"]);
    }

    #[test]
    fn build_file_diff_populates_hunks_unified_and_aligned_side_by_side_rows() {
        let old = "one\ntwo\nthree\nfour\nfive\n";
        let new = "one\nTWO\nthree\nfive\nsix\nseven\n";
        let diff = build_file_diff(old, new);
        assert_eq!(diff.old_line_count, 5);
        assert_eq!(diff.new_line_count, 6);
        assert_eq!(diff.hunks.len(), 3);

        // Hunk 0: modified "two" -> "TWO" with intraline span.
        assert_eq!(diff.hunks[0].kind, LineChangeKind::Modified);
        assert_eq!(diff.hunks[0].old_range, 1..2);
        assert_eq!(diff.hunks[0].new_range, 1..2);
        let mod_row = &diff.side_by_side_rows[diff.hunks[0].side_by_side_start_row];
        assert_eq!(mod_row.change, Some(LineChangeKind::Modified));
        assert_eq!(mod_row.hunk_idx, Some(0));
        assert!(
            mod_row
                .left
                .as_ref()
                .unwrap()
                .intraline
                .iter()
                .any(|s| s.changed)
        );
        assert!(
            mod_row
                .right
                .as_ref()
                .unwrap()
                .intraline
                .iter()
                .any(|s| s.changed)
        );

        // Hunk 1: deleted "four" -> right side has None filler.
        assert_eq!(diff.hunks[1].kind, LineChangeKind::Deleted);
        let del_row = &diff.side_by_side_rows[diff.hunks[1].side_by_side_start_row];
        assert_eq!(del_row.left.as_ref().unwrap().text, "four");
        assert!(del_row.right.is_none());

        // Hunk 2: added "six", "seven" -> left side has None fillers.
        assert_eq!(diff.hunks[2].kind, LineChangeKind::Added);
        assert_eq!(diff.hunks[2].side_by_side_row_count, 2);
        let add_start = diff.hunks[2].side_by_side_start_row;
        assert!(diff.side_by_side_rows[add_start].left.is_none());
        assert_eq!(
            diff.side_by_side_rows[add_start]
                .right
                .as_ref()
                .unwrap()
                .text,
            "six"
        );
        assert_eq!(
            diff.side_by_side_rows[add_start + 1]
                .right
                .as_ref()
                .unwrap()
                .text,
            "seven"
        );
    }

    #[test]
    fn apply_hunk_stages_and_reverts_individual_hunks_independently() {
        let base = "a\nb\nc\nd\ne\nf\n";
        let target = "a\nB1\nB2\nc\nd\nE\nf\n";
        let diff = build_file_diff(base, target);
        assert_eq!(diff.hunks.len(), 2);

        // Stage only hunk 1 ("e" -> "E"), leaving hunk 0 ("b" -> "B1\nB2") unstaged.
        let staged_second_only = apply_hunk(base, target, &diff.hunks[1], false);
        assert_eq!(staged_second_only, "a\nb\nc\nd\nE\nf\n");

        // Stage only hunk 0, leaving hunk 1 unstaged.
        let staged_first_only = apply_hunk(base, target, &diff.hunks[0], false);
        assert_eq!(staged_first_only, "a\nB1\nB2\nc\nd\ne\nf\n");

        // Revert only hunk 0 in `target`, keeping hunk 1 ("E").
        let reverted_first_only = apply_hunk(base, target, &diff.hunks[0], true);
        assert_eq!(reverted_first_only, "a\nb\nc\nd\nE\nf\n");

        // Revert only hunk 1 in `target`, keeping hunk 0 ("B1\nB2").
        let reverted_second_only = apply_hunk(base, target, &diff.hunks[1], true);
        assert_eq!(reverted_second_only, "a\nB1\nB2\nc\nd\ne\nf\n");
    }

    #[test]
    fn apply_hunk_handles_crlf_and_missing_trailing_newline() {
        let base = "first\nsecond";
        let target = "first\nsecond\nthird\n";
        let diff = build_file_diff(base, target);
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!(
            apply_hunk(base, target, &diff.hunks[0], false),
            "first\nsecond\nthird\n"
        );
        assert_eq!(
            apply_hunk(base, target, &diff.hunks[0], true),
            "first\nsecond"
        );

        let base_crlf = "one\r\ntwo\r\n";
        let target_crlf = "one\r\nTWO\r\n";
        let diff_crlf = build_file_diff(base_crlf, target_crlf);
        assert_eq!(
            apply_hunk(base_crlf, target_crlf, &diff_crlf.hunks[0], false),
            target_crlf
        );
        assert_eq!(
            apply_hunk(base_crlf, target_crlf, &diff_crlf.hunks[0], true),
            base_crlf
        );
    }
}
