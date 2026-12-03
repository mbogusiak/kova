//! Prepared syntax colors shared by the Git diff and merge views.
//!
//! Full documents are parsed on a background executor. The renderer only intersects cached,
//! line-local spans with intraline diff ranges and resolves them against the live theme.

use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;

use gpui::{
    FontStyle, FontWeight, HighlightStyle, Hsla, SharedString, StyledText, UnderlineStyle, px,
};
use kova_buffer::Buffer;
use kova_syntax::{
    Highlighter, LanguageRegistry, SyntaxEngine, SyntaxEngineConfig, detect_language,
};
use kova_theme::{SyntaxTokenKind, SyntaxTokens};
use kova_tools::git::IntralineSpan;

use crate::theme::hsla_from_rgba;

/// One line's disjoint syntax spans, with UTF-8 byte offsets local to the line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SyntaxLines {
    lines: Vec<Vec<(Range<usize>, SyntaxTokenKind)>>,
}

impl SyntaxLines {
    pub(super) fn line(&self, index: usize) -> &[(Range<usize>, SyntaxTokenKind)] {
        self.lines.get(index).map_or(&[], Vec::as_slice)
    }
}

fn engine() -> Option<&'static SyntaxEngine> {
    static ENGINE: OnceLock<Option<SyntaxEngine>> = OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let registry = LanguageRegistry::builtin().ok()?.clone();
            SyntaxEngine::new(
                registry,
                SyntaxEngineConfig {
                    worker_threads: 1,
                    ..SyntaxEngineConfig::default()
                },
            )
            .ok()
        })
        .as_ref()
}

/// Parses a full source and returns line-local spans. Rust, and parser failures, use the
/// lightweight lexical pass. Unknown extensions remain plain text.
pub(super) fn prepare(text: &str, path: &str) -> SyntaxLines {
    let extension = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    let language = detect_language(Path::new(path));
    if language.is_none() && !extension.eq_ignore_ascii_case("rs") {
        return SyntaxLines::default();
    }
    let parsed = language.and_then(|lang| {
        let snapshot = Buffer::from_text(text).snapshot();
        let tree = engine()?.parse_sync(lang, &snapshot, None).ok()?;
        Highlighter::from_builtin()
            .ok()?
            .highlight_range(&tree, &snapshot, 0..snapshot.len_bytes())
            .ok()
    });
    if let Some(spans) = parsed {
        let mut lines = split_spans(text, spans.into_iter().map(|span| (span.range, span.kind)));
        let lexical = lexical_lines(text, extension);
        for (parsed, fallback) in lines.lines.iter_mut().zip(lexical.lines) {
            fill_uncolored(parsed, fallback);
        }
        return lines;
    }
    lexical_lines(text, extension)
}

fn fill_uncolored(
    parsed: &mut Vec<(Range<usize>, SyntaxTokenKind)>,
    fallback: Vec<(Range<usize>, SyntaxTokenKind)>,
) {
    // Error nodes may be captured as a generic variable even when they are lexical keywords.
    // Keep specific Tree-sitter captures, but let the fallback correct an exact generic match.
    parsed.retain(|(range, kind)| {
        *kind != SyntaxTokenKind::Variable || !fallback.iter().any(|(lexical, _)| lexical == range)
    });
    let mut extra = Vec::new();
    for (range, kind) in fallback {
        let mut cursor = range.start;
        for (covered, _) in parsed.iter() {
            if covered.end <= cursor {
                continue;
            }
            if covered.start >= range.end {
                break;
            }
            if cursor < covered.start {
                extra.push((cursor..covered.start.min(range.end), kind));
            }
            cursor = cursor.max(covered.end);
            if cursor >= range.end {
                break;
            }
        }
        if cursor < range.end {
            extra.push((cursor..range.end, kind));
        }
    }
    parsed.extend(extra);
    parsed.sort_unstable_by_key(|(range, _)| range.start);
}

/// Aligns syntax with the displayed rows, including empty filler cells.
pub(super) fn prepare_rows(rows: &[Option<String>], path: &str) -> SyntaxLines {
    let text = rows
        .iter()
        .map(|row| row.as_deref().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    prepare(&text, path)
}

fn split_spans(
    text: &str,
    spans: impl IntoIterator<Item = (Range<usize>, SyntaxTokenKind)>,
) -> SyntaxLines {
    let mut spans = spans.into_iter().peekable();
    let mut lines = Vec::new();
    let mut line_start = 0;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let content_end = line_start + line.len();
        let raw_end = line_start + raw.len();
        let mut local = Vec::new();
        while let Some((range, kind)) = spans.peek().cloned() {
            if range.start >= raw_end {
                break;
            }
            let start = range.start.max(line_start);
            let end = range.end.min(content_end);
            if start < end
                && line.is_char_boundary(start - line_start)
                && line.is_char_boundary(end - line_start)
            {
                local.push((start - line_start..end - line_start, kind));
            }
            if range.end <= raw_end {
                spans.next();
            } else {
                break;
            }
        }
        lines.push(local);
        line_start = raw_end + 1;
    }
    SyntaxLines { lines }
}

fn lexical_lines(text: &str, extension: &str) -> SyntaxLines {
    let lines = text
        .split('\n')
        .map(|raw| {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            lex_line(line, extension)
        })
        .collect();
    SyntaxLines { lines }
}

fn lex_line(line: &str, extension: &str) -> Vec<(Range<usize>, SyntaxTokenKind)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let kind = if bytes[i..].starts_with(b"/*") {
            i = line[i + 2..]
                .find("*/")
                .map_or(bytes.len(), |end| i + 2 + end + 2);
            SyntaxTokenKind::Comment
        } else if bytes[i..].starts_with(b"//")
            || bytes[i..].starts_with(b"#")
                && matches!(extension, "yaml" | "yml" | "toml" | "groovy" | "gradle")
            || bytes[i..].starts_with(b"--") && matches!(extension, "sql" | "ddl" | "psql" | "hql")
        {
            i = bytes.len();
            SyntaxTokenKind::Comment
        } else if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            if matches!(extension, "json" | "toml" | "yaml" | "yml")
                && bytes[i..]
                    .iter()
                    .copied()
                    .find(|byte| !byte.is_ascii_whitespace())
                    == Some(b':')
            {
                SyntaxTokenKind::Property
            } else {
                SyntaxTokenKind::String
            }
        } else if bytes[i].is_ascii_digit() {
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            SyntaxTokenKind::Number
        } else if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let Some(word_kind) = lex_word(line, start..i, extension) else {
                continue;
            };
            word_kind
        } else if bytes[i] == b'@' {
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            SyntaxTokenKind::Annotation
        } else if b"=+-*/<>!&|?:".contains(&bytes[i]) {
            i += 1;
            SyntaxTokenKind::Operator
        } else {
            i += line[start..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        spans.push((start..i, kind));
    }
    spans
}

fn lex_word(line: &str, range: Range<usize>, extension: &str) -> Option<SyntaxTokenKind> {
    let word = &line[range.clone()];
    let bytes = line.as_bytes();
    let next = bytes[range.end..]
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace());
    if matches!(extension, "yaml" | "yml" | "json" | "toml")
        && next.is_some_and(|byte| byte == b':' || byte == b'=')
    {
        Some(SyntaxTokenKind::Property)
    } else if matches!(extension, "xml" | "pom" | "xsd")
        && (range.start > 0 && bytes[range.start - 1] == b'<'
            || range.start > 1 && &bytes[range.start - 2..range.start] == b"</")
    {
        Some(SyntaxTokenKind::Type)
    } else if matches!(word, "true" | "false" | "null" | "None") {
        Some(SyntaxTokenKind::Boolean)
    } else if matches!(extension, "sql" | "ddl" | "psql" | "hql")
        && [
            "select", "from", "where", "insert", "update", "delete", "create", "table", "alter",
            "join", "as", "into", "values",
        ]
        .iter()
        .any(|keyword| word.eq_ignore_ascii_case(keyword))
    {
        Some(SyntaxTokenKind::Keyword)
    } else if matches!(
        word,
        "if" | "else"
            | "return"
            | "for"
            | "while"
            | "match"
            | "when"
            | "try"
            | "catch"
            | "throw"
            | "break"
            | "continue"
    ) {
        Some(SyntaxTokenKind::KeywordControl)
    } else if matches!(
        word,
        "class"
            | "interface"
            | "enum"
            | "public"
            | "private"
            | "protected"
            | "static"
            | "final"
            | "fun"
            | "val"
            | "var"
            | "let"
            | "mut"
            | "fn"
            | "struct"
            | "impl"
            | "use"
            | "mod"
            | "pub"
            | "trait"
            | "const"
            | "package"
            | "import"
            | "new"
    ) {
        Some(SyntaxTokenKind::Keyword)
    } else if matches!(
        word,
        "int" | "long" | "boolean" | "void" | "String" | "str" | "i32" | "u32" | "usize" | "bool"
    ) {
        Some(SyntaxTokenKind::TypeBuiltin)
    } else if word.chars().next().is_some_and(char::is_uppercase) {
        Some(SyntaxTokenKind::Type)
    } else {
        None
    }
}

/// Builds disjoint GPUI highlights from syntax and intraline change ranges. The row background
/// belongs to the parent cell, while a changed fragment gets its stronger background here.
pub(super) fn styled_text(
    text: &str,
    syntax: &[(Range<usize>, SyntaxTokenKind)],
    intraline: &[IntralineSpan],
    strong: Hsla,
    tokens: &SyntaxTokens,
) -> StyledText {
    let highlights = composed_highlights(text, syntax, intraline, strong, tokens);
    StyledText::new(SharedString::from(text.to_owned())).with_highlights(highlights)
}

fn composed_highlights(
    text: &str,
    syntax: &[(Range<usize>, SyntaxTokenKind)],
    intraline: &[IntralineSpan],
    strong: Hsla,
    tokens: &SyntaxTokens,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut cuts = vec![0, text.len()];
    for range in syntax
        .iter()
        .map(|(range, _)| range)
        .chain(intraline.iter().map(|span| &span.range))
    {
        if range.start <= range.end
            && range.end <= text.len()
            && text.is_char_boundary(range.start)
            && text.is_char_boundary(range.end)
        {
            cuts.extend([range.start, range.end]);
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    cuts.windows(2)
        .filter_map(|pair| {
            let range = pair[0]..pair[1];
            let kind = syntax
                .iter()
                .find(|(span, _)| span.start <= range.start && range.end <= span.end)
                .map(|(_, kind)| *kind);
            let changed = intraline.iter().any(|span| {
                span.changed && span.range.start <= range.start && range.end <= span.range.end
            });
            if kind.is_none() && !changed {
                return None;
            }
            let mut style = HighlightStyle::default();
            if let Some(kind) = kind {
                let token = tokens.style(kind);
                let color = hsla_from_rgba(token.fg);
                style.color = Some(color);
                style.font_weight = token.bold.then_some(FontWeight::BOLD);
                style.font_style = token.italic.then_some(FontStyle::Italic);
                style.underline = token.underline.then_some(UnderlineStyle {
                    thickness: px(1.0),
                    color: Some(color),
                    wavy: false,
                });
            }
            if changed {
                style.background_color = Some(strong);
            }
            Some((range, style))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kova_theme::{AetherTheme, BuiltinTheme};

    #[test]
    fn full_java_parse_maps_multiline_syntax_to_local_lines() {
        let lines = prepare(
            "class Café {\n  String name = \"abc\";\n}\n",
            "src/Cafe.java",
        );
        assert!(
            lines
                .line(0)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::Keyword)
        );
        assert!(
            lines
                .line(1)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::String)
        );
        assert!(
            lines
                .line(1)
                .iter()
                .all(|(range, _)| range.end <= "  String name = \"abc\";".len())
        );
    }

    #[test]
    fn lexical_fallback_handles_rust_and_unknown_files() {
        let rust = prepare("pub fn run() { let x = 42; }", "src/lib.rs");
        assert!(
            rust.line(0)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::Keyword)
        );
        assert!(
            rust.line(0)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::Number)
        );
        assert_eq!(prepare("pub fn run() {}", "README").line(0), []);
    }

    #[test]
    fn invalid_java_line_uses_lexical_fallback() {
        let lines = prepare("class A {\nreturn 1;\n}\n", "A.java");
        assert!(
            lines
                .line(1)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::KeywordControl),
            "{:?}",
            lines.line(1),
        );
    }

    #[test]
    fn lexical_fallback_covers_all_requested_file_types() {
        let cases = [
            ("java", "public class A {}", SyntaxTokenKind::Keyword),
            ("kt", "fun main() {}", SyntaxTokenKind::Keyword),
            ("rs", "let x = 1", SyntaxTokenKind::Keyword),
            ("yaml", "name: value", SyntaxTokenKind::Property),
            ("xml", "<root>", SyntaxTokenKind::Type),
            ("groovy", "def x = 1", SyntaxTokenKind::Number),
            ("sql", "select * from users", SyntaxTokenKind::Keyword),
            ("json", "\"name\": true", SyntaxTokenKind::Property),
            ("toml", "name = \"value\"", SyntaxTokenKind::Property),
        ];
        for (extension, source, expected) in cases {
            assert!(
                lex_line(source, extension)
                    .iter()
                    .any(|(_, kind)| *kind == expected),
                "missing {expected:?} fallback for {extension}",
            );
        }
    }

    #[test]
    fn row_alignment_keeps_filler_cells() {
        let rows = vec![Some("class A {".to_owned()), None, Some("}".to_owned())];
        let lines = prepare_rows(&rows, "A.java");
        assert_eq!(lines.lines.len(), 3);
        assert_eq!(lines.line(1), []);
    }

    #[test]
    fn syntax_and_intraline_background_compose() {
        let theme = AetherTheme::builtin(BuiltinTheme::KovaIslandsDark);
        let text = "let value = 42";
        let syntax = lex_line(text, "rs");
        let intraline = vec![
            IntralineSpan {
                range: 0..3,
                changed: true,
            },
            IntralineSpan {
                range: 4..9,
                changed: true,
            },
        ];
        let strong = hsla_from_rgba(theme.tokens.gutter.git_added);
        let highlights =
            composed_highlights(text, &syntax, &intraline, strong, &theme.tokens.syntax);
        assert!(
            highlights.iter().any(|(range, style)| {
                range == &(4..9) && style.background_color == Some(strong)
            })
        );
        assert!(highlights.iter().any(|(range, style)| {
            range == &(0..3)
                && style.color == Some(hsla_from_rgba(theme.tokens.syntax.keyword.fg))
                && style.background_color == Some(strong)
        }));
        assert!(
            syntax
                .iter()
                .any(|(range, kind)| range == &(0..3) && *kind == SyntaxTokenKind::Keyword)
        );
        assert_eq!(intraline[1].range, 4..9);
    }
}
