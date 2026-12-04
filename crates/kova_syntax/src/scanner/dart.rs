//! Bounded lexical Dart highlighter and brace/comment folder.

use kova_theme::SyntaxTokenKind;

use crate::error::SyntaxError;
use crate::folding::{FoldKind, FoldRange};
use crate::scanner::{LineIndex, ScanBudget, ScannedDocument, SpanBuilder, finalize_folds};

/// Scans Dart source, producing lexical highlighting and nested brace/comment folds.
///
/// This deliberately uses a lightweight lexer instead of a Tree-sitter grammar; it does not
/// build a Dart AST or report semantic diagnostics.
#[allow(
    clippy::too_many_lines,
    reason = "the bounded lexical scanner keeps token and fold state transitions together"
)]
pub(crate) fn scan(
    source: &str,
    budget: &mut ScanBudget<'_>,
) -> Result<ScannedDocument, SyntaxError> {
    let bytes = source.as_bytes();
    let lines = LineIndex::new(source);
    let mut spans = SpanBuilder::with_capacity(source.len() / 4 + 16);
    let mut folds = Vec::new();
    let mut braces: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        budget.tick()?;
        if bytes[pos].is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if bytes[pos..].starts_with(b"//") {
            let start = pos;
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            spans.push(start, pos, SyntaxTokenKind::Comment);
            continue;
        }
        if bytes[pos..].starts_with(b"/*") {
            let start = pos;
            pos += 2;
            while pos + 1 < bytes.len() && !bytes[pos..].starts_with(b"*/") {
                pos += 1;
            }
            pos = (pos + 2).min(bytes.len());
            spans.push(start, pos, SyntaxTokenKind::Comment);
            let start_line = lines.line_at(start);
            let end_line = lines.line_at(pos.saturating_sub(1));
            if end_line > start_line {
                folds.push(FoldRange {
                    start_line,
                    end_line,
                    collapsed_byte_range: start..pos,
                    kind: FoldKind::Comment,
                    default_collapsed: false,
                    placeholder: "/* … */",
                });
            }
            continue;
        }
        if matches!(bytes[pos], b'\'' | b'"') {
            let start = pos;
            let quote = bytes[pos];
            let triple = bytes
                .get(pos..pos + 3)
                .is_some_and(|s| s == [quote, quote, quote]);
            pos += if triple { 3 } else { 1 };
            while pos < bytes.len() {
                if bytes[pos] == b'\\' {
                    pos = (pos + 2).min(bytes.len());
                    continue;
                }
                if triple
                    && bytes
                        .get(pos..pos + 3)
                        .is_some_and(|s| s == [quote, quote, quote])
                {
                    pos += 3;
                    break;
                }
                if !triple && bytes[pos] == quote {
                    pos += 1;
                    break;
                }
                pos += 1;
            }
            spans.push(start, pos, SyntaxTokenKind::String);
            continue;
        }
        if bytes[pos] == b'{' {
            braces.push((pos, lines.line_at(pos)));
            spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
            pos += 1;
            continue;
        }
        if bytes[pos] == b'}' {
            if let Some((start, start_line)) = braces.pop() {
                let end_line = lines.line_at(pos);
                if end_line > start_line {
                    folds.push(FoldRange {
                        start_line,
                        end_line,
                        collapsed_byte_range: start..pos + 1,
                        kind: FoldKind::Block,
                        default_collapsed: false,
                        placeholder: "{ … }",
                    });
                }
            }
            spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
            pos += 1;
            continue;
        }
        if bytes[pos].is_ascii_digit() {
            let start = pos;
            pos += 1;
            while pos < bytes.len()
                && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'.' | b'_'))
            {
                pos += 1;
            }
            spans.push(start, pos, SyntaxTokenKind::Number);
            continue;
        }
        if bytes[pos].is_ascii_alphabetic() || bytes[pos] == b'_' || bytes[pos] == b'$' {
            let start = pos;
            pos += 1;
            while pos < bytes.len()
                && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'_' | b'$'))
            {
                pos += 1;
            }
            let word = &source[start..pos];
            let kind = if matches!(word, "true" | "false" | "null") {
                Some(SyntaxTokenKind::Boolean)
            } else if matches!(
                word,
                "if" | "else"
                    | "for"
                    | "while"
                    | "switch"
                    | "case"
                    | "break"
                    | "continue"
                    | "return"
                    | "throw"
                    | "try"
                    | "catch"
                    | "finally"
                    | "await"
                    | "yield"
                    | "async"
                    | "in"
                    | "is"
                    | "as"
            ) {
                Some(SyntaxTokenKind::KeywordControl)
            } else if matches!(
                word,
                "class"
                    | "mixin"
                    | "enum"
                    | "extension"
                    | "typedef"
                    | "var"
                    | "final"
                    | "const"
                    | "late"
                    | "static"
                    | "abstract"
                    | "sealed"
                    | "required"
                    | "factory"
                    | "operator"
                    | "import"
                    | "export"
                    | "part"
                    | "library"
                    | "show"
                    | "hide"
                    | "void"
            ) {
                Some(SyntaxTokenKind::Keyword)
            } else if matches!(
                word,
                "int" | "double" | "String" | "bool" | "dynamic" | "Object" | "Never"
            ) {
                Some(SyntaxTokenKind::TypeBuiltin)
            } else {
                None
            };
            if let Some(kind) = kind {
                spans.push(start, pos, kind);
            }
            continue;
        }
        pos += 1;
    }
    let total_lines = lines.line_count();
    finalize_folds(&mut folds, total_lines, source.len());
    Ok(ScannedDocument {
        source_len: source.len(),
        spans: spans.finish(source),
        folds,
        structure: Vec::new(),
        enclosing_ranges: Vec::new(),
        diagnostics: Vec::new(),
    })
}
