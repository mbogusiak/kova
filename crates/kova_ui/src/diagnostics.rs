//! Headless per-document diagnostic aggregation for the editor shell (`KOVA-076`).
//!
//! Each open document keeps four tiers of diagnostics ([`DocumentDiagnosticsState`]):
//! Tree-sitter syntax errors, instant local semantic analysis, live LSP
//! (`textDocument/publishDiagnostics`) and build/compiler problems. LSP and build entries arrive
//! with line/column positions and are converted to UTF-8 buffer byte ranges against the
//! document text at push time, so files opened after a build still get their markers.

use std::ops::Range;

use kova_buffer::Utf16Range;
use kova_core::diagnostics::{
    DiagnosticHighlightKind, DiagnosticSeverity, DiagnosticSource, EditorDiagnostic,
    merge_document_diagnostics,
};
use kova_syntax::SyntaxDiagnostic;

use crate::dock::{ProblemEntry, ProblemSeverity};

/// One language-server diagnostic in UTF-16 coordinates, as published by the server
/// (`textDocument/publishDiagnostics`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnosticInput {
    /// Affected range (0-based rows, UTF-16 columns).
    pub range: Utf16Range,
    /// Severity (`Hint` maps to [`DiagnosticSeverity::Info`]).
    pub severity: DiagnosticSeverity,
    /// Optional server-specific code.
    pub code: Option<String>,
    /// Human-readable message.
    pub message: String,
}

/// All diagnostic tiers of one open document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentDiagnosticsState {
    /// Tree-sitter parse errors (already in byte ranges of the analyzed snapshot).
    pub local_syntax: Vec<EditorDiagnostic>,
    /// Instant local unresolved-symbol diagnostics.
    pub local_semantic: Vec<EditorDiagnostic>,
    /// Buffer revision that produced [`Self::local_semantic`].
    pub local_revision: Option<u64>,
    /// Latest LSP diagnostics.
    pub lsp: Vec<LspDiagnosticInput>,
    /// Document version the LSP diagnostics were computed for.
    pub lsp_version: Option<i32>,
    /// Build / compiler problems.
    pub build: Vec<ProblemEntry>,
}

impl DocumentDiagnosticsState {
    /// Returns `true` when no tier holds any diagnostic.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.local_syntax.is_empty()
            && self.local_semantic.is_empty()
            && self.lsp.is_empty()
            && self.build.is_empty()
    }

    /// Merges every tier into the list rendered by the editor, converting LSP and build
    /// positions against `text` (the current document contents).
    #[must_use]
    pub fn merged(&self, text: &str) -> Vec<EditorDiagnostic> {
        let lines = LineIndex::new(text);
        let lsp: Vec<EditorDiagnostic> = self
            .lsp
            .iter()
            .map(|d| lsp_to_editor_diagnostic(text, &lines, d))
            .collect();
        let build: Vec<EditorDiagnostic> = self
            .build
            .iter()
            .map(|p| problem_to_editor_diagnostic(text, &lines, p))
            .collect();
        let clamp = |d: &EditorDiagnostic| clamp_diagnostic(text, d.clone());
        let syntax: Vec<EditorDiagnostic> = self.local_syntax.iter().map(clamp).collect();
        let semantic: Vec<EditorDiagnostic> = self.local_semantic.iter().map(clamp).collect();
        merge_document_diagnostics(&syntax, &semantic, &lsp, false, &build)
    }
}

/// Highest severity among `diagnostics` (`Error` > `Warning` > `Info`), used to colour editor
/// tabs.
#[must_use]
pub fn highest_severity(diagnostics: &[EditorDiagnostic]) -> Option<DiagnosticSeverity> {
    diagnostics.iter().map(|d| d.severity).min()
}

/// Converts Tree-sitter / scanner syntax errors of `text` into [`EditorDiagnostic`]s.
///
/// Scanner diagnostics carry an empty `byte_range`; their span is derived from the 0-based
/// `line` / `col` instead (one character, or the preceding one at end of line).
#[must_use]
pub fn syntax_to_editor_diagnostics(
    text: &str,
    diagnostics: &[SyntaxDiagnostic],
) -> Vec<EditorDiagnostic> {
    let lines = LineIndex::new(text);
    diagnostics
        .iter()
        .map(|d| {
            let range = if d.byte_range.is_empty() {
                let at = lines.byte_at(text, d.line, d.col);
                anchor_char_range(text, at)
            } else {
                clamp_range(text, d.byte_range.clone())
            };
            EditorDiagnostic {
                range,
                line: d.line + 1,
                col: d.col + 1,
                severity: DiagnosticSeverity::Error,
                kind: DiagnosticHighlightKind::SyntaxOrType,
                source: DiagnosticSource::LocalSyntax,
                code: None,
                message: d.message.clone(),
            }
        })
        .collect()
}

/// Converts one LSP diagnostic (UTF-16 columns) into a byte-range [`EditorDiagnostic`].
#[must_use]
pub fn lsp_diagnostic_to_editor(text: &str, diagnostic: &LspDiagnosticInput) -> EditorDiagnostic {
    lsp_to_editor_diagnostic(text, &LineIndex::new(text), diagnostic)
}

/// Converts one build [`ProblemEntry`] (1-based line/column) into an [`EditorDiagnostic`]
/// spanning the identifier at that position (or one character).
#[must_use]
pub fn build_problem_to_editor(text: &str, problem: &ProblemEntry) -> EditorDiagnostic {
    problem_to_editor_diagnostic(text, &LineIndex::new(text), problem)
}

/// Converts merged diagnostics into `Problems` tab rows for `file`, skipping `Build` entries
/// (the panel lists those separately).
#[must_use]
pub fn editor_diagnostics_to_problems(
    file: &str,
    diagnostics: &[EditorDiagnostic],
) -> Vec<ProblemEntry> {
    diagnostics
        .iter()
        .filter(|d| d.source != DiagnosticSource::Build)
        .map(|d| ProblemEntry {
            file: file.to_owned(),
            line: d.line,
            col: d.col,
            severity: match d.severity {
                DiagnosticSeverity::Error => ProblemSeverity::Error,
                DiagnosticSeverity::Warning | DiagnosticSeverity::Info => ProblemSeverity::Warning,
            },
            message: d.message.clone(),
        })
        .collect()
}

fn lsp_to_editor_diagnostic(
    text: &str,
    lines: &LineIndex,
    diagnostic: &LspDiagnosticInput,
) -> EditorDiagnostic {
    let start = lines.byte_at_utf16(
        text,
        diagnostic.range.start.row,
        diagnostic.range.start.column,
    );
    let end = lines
        .byte_at_utf16(text, diagnostic.range.end.row, diagnostic.range.end.column)
        .max(start);
    let range = if start == end {
        anchor_char_range(text, start)
    } else {
        start..end
    };
    let col = start.saturating_sub(lines.line_start(diagnostic.range.start.row)) + 1;
    EditorDiagnostic {
        range,
        line: diagnostic.range.start.row + 1,
        col,
        severity: diagnostic.severity,
        kind: DiagnosticHighlightKind::SyntaxOrType,
        source: DiagnosticSource::Lsp,
        code: diagnostic.code.clone(),
        message: diagnostic.message.clone(),
    }
}

fn problem_to_editor_diagnostic(
    text: &str,
    lines: &LineIndex,
    problem: &ProblemEntry,
) -> EditorDiagnostic {
    let row = problem.line.saturating_sub(1);
    let at = lines.byte_at(text, row, problem.col.saturating_sub(1));
    let ident_end = text[at..]
        .char_indices()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_' || *c == '$'))
        .map_or(text.len(), |(i, _)| at + i);
    let range = if ident_end > at {
        at..ident_end
    } else {
        anchor_char_range(text, at)
    };
    EditorDiagnostic {
        range,
        line: problem.line.max(1),
        col: problem.col.max(1),
        severity: match problem.severity {
            ProblemSeverity::Error => DiagnosticSeverity::Error,
            ProblemSeverity::Warning => DiagnosticSeverity::Warning,
        },
        kind: DiagnosticHighlightKind::SyntaxOrType,
        source: DiagnosticSource::Build,
        code: None,
        message: problem.message.clone(),
    }
}

/// Clamps a (possibly stale) diagnostic range to `text`, snapping to char boundaries.
fn clamp_diagnostic(text: &str, mut diagnostic: EditorDiagnostic) -> EditorDiagnostic {
    diagnostic.range = clamp_range(text, diagnostic.range);
    diagnostic
}

fn clamp_range(text: &str, range: Range<usize>) -> Range<usize> {
    let start = floor_boundary(text, range.start);
    let end = floor_boundary(text, range.end).max(start);
    start..end
}

/// One-character span at `at`, or the preceding character when `at` sits on a line break or
/// at the end of the text (missing `;` / `)` anchors).
fn anchor_char_range(text: &str, at: usize) -> Range<usize> {
    let at = floor_boundary(text, at);
    let next = text[at..].chars().next();
    match next {
        Some(c) if c != '\n' && c != '\r' => at..at + c.len_utf8(),
        _ => match text[..at].char_indices().next_back() {
            Some((i, c)) if c != '\n' => i..at,
            _ => at..at,
        },
    }
}

fn floor_boundary(text: &str, byte: usize) -> usize {
    let mut idx = byte.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Byte offsets of every line start in a text.
struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        Self { starts }
    }

    fn line_start(&self, row: usize) -> usize {
        self.starts
            .get(row)
            .copied()
            .unwrap_or_else(|| self.starts.last().copied().unwrap_or(0))
    }

    fn line_text<'a>(&self, text: &'a str, row: usize) -> (usize, &'a str) {
        let start = self.line_start(row).min(text.len());
        let end = self
            .starts
            .get(row + 1)
            .map_or(text.len(), |next| next.saturating_sub(1))
            .clamp(start, text.len());
        let line = &text[start..end];
        (start, line.strip_suffix('\r').unwrap_or(line))
    }

    /// Byte offset of 0-based `(row, byte_col)`, clamped to the line.
    fn byte_at(&self, text: &str, row: usize, byte_col: usize) -> usize {
        if row >= self.starts.len() {
            return text.len();
        }
        let (start, line) = self.line_text(text, row);
        start + floor_boundary(line, byte_col)
    }

    /// Byte offset of 0-based `(row, utf16_col)`, clamped to the line.
    fn byte_at_utf16(&self, text: &str, row: usize, utf16_col: usize) -> usize {
        if row >= self.starts.len() {
            return text.len();
        }
        let (start, line) = self.line_text(text, row);
        let mut units = 0usize;
        for (i, c) in line.char_indices() {
            if units >= utf16_col {
                return start + i;
            }
            units += c.len_utf16();
        }
        start + line.len()
    }
}

#[cfg(test)]
mod tests {
    use kova_buffer::Utf16Point;

    use super::*;

    fn problem(line: usize, col: usize) -> ProblemEntry {
        ProblemEntry {
            file: "A.java".to_owned(),
            line,
            col,
            severity: ProblemSeverity::Error,
            message: "cannot find symbol".to_owned(),
        }
    }

    #[test]
    fn build_problem_spans_identifier_at_position() {
        let text = "class A {\n  int x = nonNull;\n}\n";
        let diag = build_problem_to_editor(text, &problem(2, 11));
        assert_eq!(&text[diag.range.clone()], "nonNull");
        assert_eq!(diag.source, DiagnosticSource::Build);
        assert_eq!(diag.kind, DiagnosticHighlightKind::SyntaxOrType);
    }

    #[test]
    fn lsp_utf16_columns_convert_to_utf8_bytes() {
        let text = "// żółw\nString s = bad;\n";
        let diag = lsp_diagnostic_to_editor(
            text,
            &LspDiagnosticInput {
                range: Utf16Range {
                    start: Utf16Point { row: 1, column: 11 },
                    end: Utf16Point { row: 1, column: 14 },
                },
                severity: DiagnosticSeverity::Error,
                code: Some("16777218".to_owned()),
                message: "bad cannot be resolved".to_owned(),
            },
        );
        assert_eq!(&text[diag.range.clone()], "bad");
        assert_eq!((diag.line, diag.col), (2, 12));

        let first_line = lsp_diagnostic_to_editor(
            text,
            &LspDiagnosticInput {
                range: Utf16Range {
                    start: Utf16Point { row: 0, column: 3 },
                    end: Utf16Point { row: 0, column: 7 },
                },
                severity: DiagnosticSeverity::Warning,
                code: None,
                message: "w".to_owned(),
            },
        );
        assert_eq!(&text[first_line.range], "żółw");
    }

    #[test]
    fn scanner_diagnostics_without_byte_range_anchor_to_line_and_column() {
        let text = "a: b\nkey: [\n";
        let diags = syntax_to_editor_diagnostics(
            text,
            &[SyntaxDiagnostic {
                line: 1,
                col: 5,
                end_line: 1,
                end_col: 5,
                byte_range: 0..0,
                message: "Syntax error: unclosed `[`".to_owned(),
            }],
        );
        assert_eq!(&text[diags[0].range.clone()], "[");
        assert_eq!((diags[0].line, diags[0].col), (2, 6));
    }

    #[test]
    fn merged_state_keeps_tiers_and_tab_severity_reflects_highest() {
        let text = "class A {\n  int x = nonNull\n}\n";
        let mut state = DocumentDiagnosticsState {
            build: vec![problem(2, 11)],
            ..DocumentDiagnosticsState::default()
        };
        state.build[0].severity = ProblemSeverity::Warning;
        let merged = state.merged(text);
        assert_eq!(merged.len(), 1);
        assert_eq!(highest_severity(&merged), Some(DiagnosticSeverity::Warning));

        state.local_syntax = syntax_to_editor_diagnostics(
            text,
            &[SyntaxDiagnostic {
                line: 1,
                col: 17,
                end_line: 1,
                end_col: 17,
                byte_range: 0..0,
                message: "Syntax error: missing `;`".to_owned(),
            }],
        );
        let merged = state.merged(text);
        assert_eq!(merged.len(), 2);
        assert_eq!(highest_severity(&merged), Some(DiagnosticSeverity::Error));
        assert_eq!(highest_severity(&[]), None);

        let rows = editor_diagnostics_to_problems("A.java", &merged);
        assert_eq!(rows.len(), 1, "build rows are listed separately");
        assert_eq!(rows[0].line, 2);
    }

    #[test]
    fn stale_local_ranges_are_clamped_to_current_text() {
        let state = DocumentDiagnosticsState {
            local_semantic: vec![EditorDiagnostic {
                range: 5..500,
                line: 1,
                col: 6,
                severity: DiagnosticSeverity::Error,
                kind: DiagnosticHighlightKind::UnresolvedSymbol,
                source: DiagnosticSource::LocalSemantic,
                code: None,
                message: "Cannot resolve symbol 'x'".to_owned(),
            }],
            ..DocumentDiagnosticsState::default()
        };
        let merged = state.merged("short");
        assert_eq!(merged[0].range, 5..5);
    }
}
