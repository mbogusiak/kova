//! Integration tests for KOVA-126: TSX/JSX highlighting & folding (components vs HTML tags,
//! props, TypeScript types/generics/decorators) and CSS/SCSS/HTML lexical scanners.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests assert TSX, JSX, CSS, and HTML highlighting and folding invariants"
)]

use kova_buffer::{Buffer, BufferSnapshot};
use kova_syntax::{
    FoldKind, HighlightSpan, Highlighter, LanguageRegistry, SyntaxEngine, SyntaxEngineConfig,
    SyntaxTree, extract_folds,
};
use kova_theme::{SyntaxLanguage, SyntaxTokenKind};

fn setup() -> (SyntaxEngine, Highlighter) {
    let registry = LanguageRegistry::builtin().expect("builtin registry initializes");
    let highlighter = Highlighter::new(registry.clone());
    let engine = SyntaxEngine::new(registry.clone(), SyntaxEngineConfig::default())
        .expect("SyntaxEngine initializes");
    (engine, highlighter)
}

fn parse(
    engine: &SyntaxEngine,
    language: SyntaxLanguage,
    source: &str,
) -> (BufferSnapshot, SyntaxTree) {
    let buffer = Buffer::from_text(source);
    let snapshot = buffer.snapshot();
    let tree = engine
        .parse_sync(language, &snapshot, None)
        .expect("parse succeeds");
    (snapshot, tree)
}

fn assert_span_invariants(spans: &[HighlightSpan], source: &str) {
    for span in spans {
        assert!(
            span.range.start < span.range.end,
            "span must be non-empty: {span:?}"
        );
        assert!(
            span.range.end <= source.len(),
            "span escaped source length: {span:?}"
        );
        assert!(
            source.is_char_boundary(span.range.start) && source.is_char_boundary(span.range.end),
            "span not on UTF-8 boundary: {span:?}"
        );
    }
    for pair in spans.windows(2) {
        assert!(
            pair[0].range.end <= pair[1].range.start,
            "spans must be strictly sorted & disjoint: {:?} followed by {:?}",
            pair[0],
            pair[1]
        );
    }
}

fn has_token(spans: &[HighlightSpan], source: &str, text: &str, kind: SyntaxTokenKind) -> bool {
    spans
        .iter()
        .any(|s| &source[s.range.clone()] == text && s.kind == kind)
}

fn assert_tokens(spans: &[HighlightSpan], source: &str, expected: &[(&str, SyntaxTokenKind)]) {
    let actual: Vec<(&str, SyntaxTokenKind)> = spans
        .iter()
        .map(|s| (&source[s.range.clone()], s.kind))
        .collect();
    for &(text, kind) in expected {
        assert!(
            has_token(spans, source, text, kind),
            "expected ({text:?}, {kind:?}) in {actual:?}"
        );
    }
}

#[test]
fn tsx_highlights_types_generics_components_html_tags_and_props() {
    let source = r#"import {
  useState,
  useCallback,
} from "react";

interface ButtonProps {
  readonly label: string;
  count?: number;
  onClick: () => void;
}

type ThemeKey = keyof ButtonProps;

enum Status {
  Active = "active",
  Idle = "idle",
}

@sealed
abstract class BaseWidget implements ButtonProps {
  readonly label: string = "ok";
  onClick = () => {};
}

export function CounterCard({ label, onClick }: ButtonProps) {
  const [text, setText] = useState<string>("hello");
  const mode = Status.Active satisfies Status;
  const raw = text as string;

  return (
    <>
      <MyButton onClick={onClick} disabled={false}>
        <div className="card-body">
          <span>{label}</span>
        </div>
      </MyButton>
      <Modal.Header />
    </>
  );
}
"#;

    let (engine, highlighter) = setup();
    let (snapshot, tree) = parse(&engine, SyntaxLanguage::TypeScript, source);
    assert!(!tree.has_error(), "TSX sample should parse without errors");

    let spans = highlighter
        .highlight_range(&tree, &snapshot, 0..snapshot.len_bytes())
        .expect("highlight_range succeeds");
    assert_span_invariants(&spans, source);

    assert_tokens(
        &spans,
        source,
        &[
            // TypeScript keywords & modifiers
            ("interface", SyntaxTokenKind::Keyword),
            ("readonly", SyntaxTokenKind::Keyword),
            ("type", SyntaxTokenKind::Keyword),
            ("keyof", SyntaxTokenKind::Keyword),
            ("enum", SyntaxTokenKind::Keyword),
            ("abstract", SyntaxTokenKind::Keyword),
            ("implements", SyntaxTokenKind::Keyword),
            ("satisfies", SyntaxTokenKind::Keyword),
            ("as", SyntaxTokenKind::Keyword),
            // Types & builtins
            ("ButtonProps", SyntaxTokenKind::Type),
            ("ThemeKey", SyntaxTokenKind::Type),
            ("Status", SyntaxTokenKind::Type),
            ("string", SyntaxTokenKind::TypeBuiltin),
            ("number", SyntaxTokenKind::TypeBuiltin),
            ("void", SyntaxTokenKind::TypeBuiltin),
            // Decorator (coalesced with `@`)
            ("@sealed", SyntaxTokenKind::Annotation),
            // Hook call & function declaration
            ("CounterCard", SyntaxTokenKind::Function),
            ("useState", SyntaxTokenKind::Function),
            // React components (PascalCase) -> Type (via @constructor)
            ("MyButton", SyntaxTokenKind::Type),
            ("Modal", SyntaxTokenKind::Type),
            ("Header", SyntaxTokenKind::Type),
            // Native HTML tags (lowercase) -> Keyword (via @tag)
            ("div", SyntaxTokenKind::Keyword),
            ("span", SyntaxTokenKind::Keyword),
            // JSX props / attributes -> Property (via @tag.attribute)
            ("onClick", SyntaxTokenKind::Property),
            ("disabled", SyntaxTokenKind::Property),
            ("className", SyntaxTokenKind::Property),
            // JSX expression delimiters -> StringEscape (via @punctuation.special)
            ("{", SyntaxTokenKind::StringEscape),
            ("}", SyntaxTokenKind::StringEscape),
            // Literals
            ("\"react\"", SyntaxTokenKind::String),
            ("\"card-body\"", SyntaxTokenKind::String),
            ("false", SyntaxTokenKind::Boolean),
        ],
    );

    // Ensure React component `<MyButton>` is NOT classified as a native HTML tag (Keyword),
    // and native HTML tag `<div>` is NOT classified as a React component (Type).
    assert!(
        !has_token(&spans, source, "MyButton", SyntaxTokenKind::Keyword),
        "React component MyButton should be Type, not Keyword"
    );
    assert!(
        !has_token(&spans, source, "div", SyntaxTokenKind::Type),
        "HTML tag div should be Keyword, not Type"
    );
}

#[test]
fn jsx_highlights_components_vs_html_tags_and_props() {
    let source = r#"export function Banner({ title }) {
  return (
    <Card variant="elevated">
      <section className="hero">
        <h1>{title}</h1>
      </section>
    </Card>
  );
}
"#;
    let (engine, highlighter) = setup();
    let (snapshot, tree) = parse(&engine, SyntaxLanguage::JavaScript, source);
    assert!(!tree.has_error(), "JSX sample should parse cleanly");

    let spans = highlighter
        .highlight_range(&tree, &snapshot, 0..snapshot.len_bytes())
        .expect("highlight_range succeeds");
    assert_span_invariants(&spans, source);

    assert_tokens(
        &spans,
        source,
        &[
            ("Banner", SyntaxTokenKind::Function),
            ("Card", SyntaxTokenKind::Type),
            ("section", SyntaxTokenKind::Keyword),
            ("h1", SyntaxTokenKind::Keyword),
            ("variant", SyntaxTokenKind::Property),
            ("className", SyntaxTokenKind::Property),
            ("\"elevated\"", SyntaxTokenKind::String),
        ],
    );
    assert!(!has_token(&spans, source, "Card", SyntaxTokenKind::Keyword));
    assert!(!has_token(&spans, source, "section", SyntaxTokenKind::Type));
}

#[test]
fn tsx_folds_multiline_jsx_interface_imports_and_functions() {
    let source = r#"import {
  useState,
  useEffect,
} from "react";

interface CardProps {
  title: string;
  subtitle: string;
}

export function Card(props: CardProps) {
  return (
    <section className="card">
      <header>
        <h2>{props.title}</h2>
      </header>
    </section>
  );
}
"#;
    let (engine, _) = setup();
    let (snapshot, tree) = parse(&engine, SyntaxLanguage::TypeScript, source);
    assert!(!tree.has_error());

    let folds = extract_folds(&tree, &snapshot);
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Imports && f.start_line == 0 && f.end_line == 3),
        "expected multiline import fold on lines 0..=3, got: {folds:#?}"
    );
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Type && f.start_line == 5 && f.end_line == 8),
        "expected interface_body fold on lines 5..=8, got: {folds:#?}"
    );
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Function && f.start_line == 10 && f.end_line == 18),
        "expected function fold on lines 10..=18, got: {folds:#?}"
    );
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Block && f.start_line == 12 && f.end_line == 16),
        "expected multiline jsx_element fold on lines 12..=16, got: {folds:#?}"
    );
}

#[test]
fn css_and_scss_highlight_at_rules_variables_colors_selectors_and_fold_blocks() {
    let source = r"@tailwind base;
@tailwind utilities;

/* Theme tokens
   for Kova IDE */
:root {
  --bg-dock: #111215;
  --accent: #3b82f6;
}

// SCSS nested card
.card {
  @apply rounded-md p-4;
  background-color: var(--bg-dock);
  padding: 16px 1.5rem !important;
  &:hover {
    color: #ffffff;
  }
}

@media (max-width: 768px) {
  #app {
    display: flex;
  }
}
";

    let (engine, highlighter) = setup();
    let (snapshot, tree) = parse(&engine, SyntaxLanguage::Css, source);

    let spans = highlighter
        .highlight_range(&tree, &snapshot, 0..snapshot.len_bytes())
        .expect("highlight_range succeeds");
    assert_span_invariants(&spans, source);

    assert_tokens(
        &spans,
        source,
        &[
            ("@tailwind", SyntaxTokenKind::Keyword),
            ("@apply", SyntaxTokenKind::Keyword),
            ("@media", SyntaxTokenKind::Keyword),
            (":root", SyntaxTokenKind::Annotation),
            (":hover", SyntaxTokenKind::Annotation),
            ("--bg-dock", SyntaxTokenKind::Variable),
            ("#111215", SyntaxTokenKind::Constant),
            ("#ffffff", SyntaxTokenKind::Constant),
            (".card", SyntaxTokenKind::Type),
            ("#app", SyntaxTokenKind::Type),
            ("background-color", SyntaxTokenKind::Property),
            ("padding", SyntaxTokenKind::Property),
            ("display", SyntaxTokenKind::Property),
            ("var", SyntaxTokenKind::Function),
            ("16px", SyntaxTokenKind::Number),
            ("1.5rem", SyntaxTokenKind::Number),
            ("!important", SyntaxTokenKind::KeywordControl),
            ("// SCSS nested card", SyntaxTokenKind::Comment),
        ],
    );

    let folds = extract_folds(&tree, &snapshot);
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Comment && f.start_line == 3 && f.end_line == 4),
        "expected multiline CSS block comment fold, got: {folds:#?}"
    );
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Block && f.start_line == 5 && f.end_line == 8),
        "expected :root block fold, got: {folds:#?}"
    );
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Block && f.start_line == 11 && f.end_line == 18),
        "expected .card block fold, got: {folds:#?}"
    );
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Block && f.start_line == 20 && f.end_line == 24),
        "expected @media block fold, got: {folds:#?}"
    );
}

#[test]
fn html_highlights_tags_attributes_strings_comments_entities_and_folds_elements() {
    let source = r#"<!DOCTYPE html>
<html lang="en">
  <!-- Main application
       container -->
  <body>
    <div class="app" data-id="42">
      <input type="text" placeholder="Search &amp; filter" />
      <br>
      <span>Hello &nbsp; Kova</span>
    </div>
  </body>
</html>
"#;

    let (engine, highlighter) = setup();
    let (snapshot, tree) = parse(&engine, SyntaxLanguage::Html, source);

    let spans = highlighter
        .highlight_range(&tree, &snapshot, 0..snapshot.len_bytes())
        .expect("highlight_range succeeds");
    assert_span_invariants(&spans, source);

    assert_tokens(
        &spans,
        source,
        &[
            ("<!DOCTYPE", SyntaxTokenKind::Keyword),
            ("html", SyntaxTokenKind::Keyword),
            ("body", SyntaxTokenKind::Keyword),
            ("div", SyntaxTokenKind::Keyword),
            ("input", SyntaxTokenKind::Keyword),
            ("span", SyntaxTokenKind::Keyword),
            ("lang", SyntaxTokenKind::Property),
            ("class", SyntaxTokenKind::Property),
            ("data-id", SyntaxTokenKind::Property),
            ("type", SyntaxTokenKind::Property),
            ("\"en\"", SyntaxTokenKind::String),
            ("\"app\"", SyntaxTokenKind::String),
            ("\"42\"", SyntaxTokenKind::String),
            ("&amp;", SyntaxTokenKind::StringEscape),
            ("&nbsp;", SyntaxTokenKind::StringEscape),
        ],
    );

    let folds = extract_folds(&tree, &snapshot);
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Comment && f.start_line == 2 && f.end_line == 3),
        "expected multiline HTML comment fold, got: {folds:#?}"
    );
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Block && f.start_line == 5 && f.end_line == 9),
        "expected <div class=\"app\"> fold on lines 5..=9 (void <br> must not break stack), got: {folds:#?}"
    );
    assert!(
        folds
            .iter()
            .any(|f| f.kind == FoldKind::Block && f.start_line == 1 && f.end_line == 11),
        "expected <html> root fold on lines 1..=11, got: {folds:#?}"
    );
}
