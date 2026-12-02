//! Headless tests for compilation and unresolved-symbol highlighting (`KOVA-076`):
//!
//! - diagnostic overlay on styled segments (red foreground + wavy underline),
//! - GPUI text runs carrying `wavy: true`,
//! - scrollbar tick normalization,
//! - tab severity aggregation and hover diagnostic lookup.

#![allow(
    clippy::expect_used,
    reason = "integration test harness aborts on invalid test fixtures"
)]

use kova_buffer::Buffer;
use kova_core::diagnostics::{
    DiagnosticHighlightKind, DiagnosticSeverity, DiagnosticSource, EditorDiagnostic,
};
use kova_theme::{RgbaColor, SyntaxStyle};
use kova_ui::diagnostics::{DocumentDiagnosticsState, highest_severity};
use kova_ui::editor::highlight::{StyledSegment, apply_diagnostic_styles, build_line_text_runs};
use kova_ui::editor::state::EditorState;
use kova_ui::{ProblemEntry, ProblemSeverity};

const ERROR: RgbaColor = RgbaColor::rgb(0xF7, 0x54, 0x64);
const WARNING: RgbaColor = RgbaColor::rgb(0xE5, 0xB9, 0x5C);
const FG: RgbaColor = RgbaColor::rgb(0xBC, 0xBE, 0xC4);

fn diagnostic(
    range: std::ops::Range<usize>,
    line: usize,
    kind: DiagnosticHighlightKind,
    severity: DiagnosticSeverity,
) -> EditorDiagnostic {
    EditorDiagnostic {
        range,
        line,
        col: 1,
        severity,
        kind,
        source: DiagnosticSource::LocalSemantic,
        code: None,
        message: "Cannot resolve symbol 'nonNull'".to_owned(),
    }
}

fn plain_segments(line: &str) -> Vec<StyledSegment> {
    vec![StyledSegment {
        byte_range: 0..line.len(),
        style: SyntaxStyle::new(FG),
        wavy_underline: None,
    }]
}

#[test]
fn unresolved_symbol_gets_red_foreground_and_call_errors_get_wavy_underline() {
    // Line 2 of the buffer starts at byte 20.
    let line = "    if (nonNull(x) && Objects.compare()) {";
    let start = 20;
    let non_null = line.find("nonNull").expect("fixture");
    let compare = line.find("compare").expect("fixture");
    let diagnostics = vec![
        diagnostic(
            start + non_null..start + non_null + 7,
            2,
            DiagnosticHighlightKind::UnresolvedSymbol,
            DiagnosticSeverity::Error,
        ),
        diagnostic(
            start + compare..start + compare + 9,
            2,
            DiagnosticHighlightKind::SyntaxOrType,
            DiagnosticSeverity::Error,
        ),
    ];
    let segments = apply_diagnostic_styles(
        line,
        start,
        plain_segments(line),
        &diagnostics,
        ERROR,
        WARNING,
    );

    // Tiling invariant: contiguous, covering the whole line.
    assert_eq!(segments.first().map(|s| s.byte_range.start), Some(0));
    assert_eq!(segments.last().map(|s| s.byte_range.end), Some(line.len()));
    assert!(
        segments
            .windows(2)
            .all(|w| w[0].byte_range.end == w[1].byte_range.start)
    );

    let at = |byte: usize| {
        segments
            .iter()
            .find(|s| s.byte_range.contains(&byte))
            .expect("segment")
    };
    assert_eq!(at(non_null).style.fg, ERROR);
    assert_eq!(at(non_null).wavy_underline, None);
    assert_eq!(at(compare).style.fg, FG);
    assert_eq!(at(compare).wavy_underline, Some(ERROR));
    assert_eq!(at(0).style.fg, FG);
    assert_eq!(at(0).wavy_underline, None);

    let runs = build_line_text_runs(&segments, &gpui::font("JetBrains Mono"));
    assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), line.len());
    assert!(
        runs.iter()
            .any(|r| r.underline.as_ref().is_some_and(|u| u.wavy))
    );
}

#[test]
fn zero_width_missing_token_highlights_adjacent_character() {
    let line = "    int x = 1";
    let start = 100;
    let diagnostics = vec![diagnostic(
        start + line.len()..start + line.len(),
        3,
        DiagnosticHighlightKind::SyntaxOrType,
        DiagnosticSeverity::Error,
    )];
    let segments = apply_diagnostic_styles(
        line,
        start,
        plain_segments(line),
        &diagnostics,
        ERROR,
        WARNING,
    );
    let last = segments.last().expect("segment");
    assert_eq!(last.byte_range, line.len() - 1..line.len());
    assert_eq!(last.wavy_underline, Some(ERROR));
}

#[test]
fn scrollbar_ticks_are_normalized_and_keep_highest_severity_per_line() {
    let mut state = EditorState::new(Buffer::from_text(&"x\n".repeat(100)));
    state.set_diagnostics(vec![
        diagnostic(
            0..1,
            1,
            DiagnosticHighlightKind::SyntaxOrType,
            DiagnosticSeverity::Warning,
        ),
        diagnostic(
            100..101,
            51,
            DiagnosticHighlightKind::SyntaxOrType,
            DiagnosticSeverity::Warning,
        ),
        diagnostic(
            100..101,
            51,
            DiagnosticHighlightKind::UnresolvedSymbol,
            DiagnosticSeverity::Error,
        ),
        diagnostic(
            198..199,
            500,
            DiagnosticHighlightKind::SyntaxOrType,
            DiagnosticSeverity::Error,
        ),
    ]);
    let ticks = state.scrollbar_diagnostic_ticks(100);
    assert_eq!(ticks.len(), 3);
    assert_eq!(ticks[0].line, 1);
    assert!(ticks[0].y_fraction.abs() < f32::EPSILON);
    assert_eq!(ticks[0].severity, DiagnosticSeverity::Warning);
    assert_eq!(ticks[1].line, 51);
    assert!((ticks[1].y_fraction - 0.5).abs() < 1e-6);
    assert_eq!(ticks[1].severity, DiagnosticSeverity::Error);
    assert_eq!(ticks[2].line, 100, "out-of-range lines are clamped");
    assert!(ticks.iter().all(|t| (0.0..=1.0).contains(&t.y_fraction)));

    let revision = state.diagnostics_revision();
    state.set_diagnostics(state.diagnostics().to_vec());
    assert_eq!(
        state.diagnostics_revision(),
        revision,
        "unchanged set keeps revision"
    );
}

#[test]
fn hover_lookup_finds_diagnostics_at_byte_and_in_range() {
    let mut state = EditorState::new(Buffer::from_text("String s = nonNull;\n"));
    state.set_diagnostics(vec![diagnostic(
        11..18,
        1,
        DiagnosticHighlightKind::UnresolvedSymbol,
        DiagnosticSeverity::Error,
    )]);
    assert_eq!(state.diagnostics_at_byte(14).len(), 1);
    assert_eq!(state.diagnostics_at_byte(3).len(), 0);
    assert_eq!(state.diagnostics_in_range(&(11..18)).len(), 1);
    assert_eq!(state.diagnostics_in_range(&(0..6)).len(), 0);
}

#[test]
fn tab_severity_aggregates_build_and_local_tiers() {
    let text = "class A {\n  int x = nonNull;\n}\n";
    let mut state = DocumentDiagnosticsState {
        build: vec![ProblemEntry {
            file: "A.java".to_owned(),
            line: 2,
            col: 11,
            severity: ProblemSeverity::Warning,
            message: "deprecated".to_owned(),
        }],
        ..DocumentDiagnosticsState::default()
    };
    assert_eq!(
        highest_severity(&state.merged(text)),
        Some(DiagnosticSeverity::Warning)
    );
    // Local semantic entry on `int` does not overlap the build span on `nonNull`.
    state.local_semantic = vec![diagnostic(
        12..15,
        2,
        DiagnosticHighlightKind::UnresolvedSymbol,
        DiagnosticSeverity::Error,
    )];
    let merged = state.merged(text);
    assert_eq!(highest_severity(&merged), Some(DiagnosticSeverity::Error));
    assert_eq!(merged.len(), 2);
    assert_eq!(&text[merged[0].range.clone()], "int");
    assert_eq!(&text[merged[1].range.clone()], "nonNull");
}
