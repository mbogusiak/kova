//! Headless compilation and unresolved-symbol diagnostic model (`KOVA-076`).
//!
//! Provides:
//! - Unified [`EditorDiagnostic`] types shared across `kova_core`, `kova_app`, and `kova_ui`.
//! - [`merge_document_diagnostics`] implementing three-tier precedence and deduplication
//!   (`Build` + `Lsp` > `LocalSemantic` > `LocalSyntax`).
//! - [`analyze_local_diagnostics`] (`LocalSymbolAnalyzer`), a fast (`< 15 ms`), zero-`jdt.ls`,
//!   zero-false-positive Java & Kotlin lexical/structural analyzer that resolves local scopes,
//!   imports, same-package types, and host-indexed JDK/dependency/workspace symbols via
//!   [`SymbolTypeResolver`].

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::completion::jdk_fallback::{
    has_builtin_jdk_member, has_builtin_jdk_type, resolve_builtin_jdk_fqcn,
};
use crate::navigation::SourceLanguageKind;
use crate::navigation::resolver::{
    ImportEntry, JAVA_KEYWORDS, KOTLIN_KEYWORDS, is_ident_char, is_ident_start,
    parse_package_and_imports,
};

/// Default upper bound on local semantic diagnostics emitted for a single file.
pub const DEFAULT_MAX_LOCAL_DIAGNOSTICS: usize = 100;

/// Severity of an [`EditorDiagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum DiagnosticSeverity {
    /// Compilation, syntax, or unresolved-symbol error.
    #[default]
    Error,
    /// Recoverable compiler or lint warning.
    Warning,
    /// Informational diagnostic.
    Info,
}

/// Visual rendering mode of an [`EditorDiagnostic`] inside the editor viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum DiagnosticHighlightKind {
    /// Syntax, type, or build diagnostic rendered with a wavy underline.
    #[default]
    SyntaxOrType,
    /// Unresolved identifier or type rendered with red foreground text.
    UnresolvedSymbol,
    /// Unresolved member/call rendered with both red foreground text and a wavy underline.
    Both,
}

impl DiagnosticHighlightKind {
    /// Returns `true` when this highlight kind paints a wavy underline.
    #[must_use]
    pub const fn has_wavy_underline(self) -> bool {
        matches!(self, Self::SyntaxOrType | Self::Both)
    }

    /// Returns `true` when this highlight kind overrides the token foreground color.
    #[must_use]
    pub const fn has_foreground_override(self) -> bool {
        matches!(self, Self::UnresolvedSymbol | Self::Both)
    }
}

/// Diagnostic tier that produced an [`EditorDiagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DiagnosticSource {
    /// Live language server diagnostics (`textDocument/publishDiagnostics`).
    Lsp,
    /// Compiler / build runner diagnostics (`Gradle` / `Maven` / `Cargo`).
    Build,
    /// Instant zero-`jdt.ls` local semantic analysis (`kova_core::diagnostics`).
    LocalSemantic,
    /// Instant Tree-sitter / scanner syntax parse errors (`kova_syntax`).
    LocalSyntax,
}

impl DiagnosticSource {
    /// Human-readable source label shown in hover tooltips.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lsp => "LSP",
            Self::Build => "Build",
            Self::LocalSemantic => "Local",
            Self::LocalSyntax => "Syntax",
        }
    }
}

/// Unified diagnostic entry rendered in the editor, scrollbar, tabs, and hover tooltips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDiagnostic {
    /// UTF-8 byte range in the document buffer (clamped/stale-safe on edits).
    pub range: Range<usize>,
    /// 1-based start line number.
    pub line: usize,
    /// 1-based start column.
    pub col: usize,
    /// Severity level.
    pub severity: DiagnosticSeverity,
    /// Visual highlight style in the editor.
    pub kind: DiagnosticHighlightKind,
    /// Producer tier.
    pub source: DiagnosticSource,
    /// Optional compiler/LSP diagnostic code.
    pub code: Option<String>,
    /// Human-readable diagnostic message.
    pub message: String,
}

/// Host-provided type and member resolution queries so `kova_core` remains decoupled from
/// `kova_jvm_index` (`KOVA-076`).
pub trait SymbolTypeResolver {
    /// Returns `true` when a type with canonical FQCN (e.g. `"java.util.Objects"`) exists in the
    /// JDK, dependency archives, or workspace index.
    fn has_type(&self, fqcn: &str) -> bool;

    /// Returns `true` when `package_name` contains a type named `simple_name`.
    fn has_type_in_package(&self, package_name: &str, simple_name: &str) -> bool {
        let fqcn = if package_name.is_empty() {
            simple_name.to_owned()
        } else {
            format!("{package_name}.{simple_name}")
        };
        self.has_type(&fqcn)
    }

    /// Returns `Some(true)` when `owner_fqcn` (or one of its supertypes) declares a member named
    /// `member_name`, `Some(false)` when `owner_fqcn` was definitively inspected and lacks that
    /// member, or `None` when `owner_fqcn` could not be inspected (preventing false positives).
    fn has_member_on_type(
        &self,
        owner_fqcn: &str,
        member_name: &str,
        static_only: bool,
    ) -> Option<bool>;

    /// Returns `true` when `simple_name` is declared in the workspace under `package_name`.
    fn has_workspace_type(&self, package_name: Option<&str>, simple_name: &str) -> bool;

    /// Returns `true` when the host enumerated the workspace's declared types, so an unknown
    /// capitalized name cannot be a same-package type from an unopened file. When `false`
    /// (default), unresolved type names are never flagged.
    fn knows_workspace_types(&self) -> bool {
        false
    }
}

/// Default no-op [`SymbolTypeResolver`] relying solely on `kova_core`'s built-in JDK fallback
/// catalog and same-file declarations.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopSymbolTypeResolver;

impl SymbolTypeResolver for NoopSymbolTypeResolver {
    fn has_type(&self, fqcn: &str) -> bool {
        has_builtin_jdk_type(fqcn)
    }

    fn has_member_on_type(
        &self,
        owner_fqcn: &str,
        member_name: &str,
        static_only: bool,
    ) -> Option<bool> {
        has_builtin_jdk_member(owner_fqcn, member_name, static_only)
    }

    fn has_workspace_type(&self, _package_name: Option<&str>, _simple_name: &str) -> bool {
        false
    }
}

/// Configuration and workspace context passed to [`analyze_local_diagnostics`].
#[derive(Debug, Clone)]
pub struct LocalAnalysisContext<'a> {
    /// Source language (`Java` or `Kotlin`; other languages return no local semantic diagnostics).
    pub language: SourceLanguageKind,
    /// Simple type names declared in the same package across open buffers or workspace files.
    pub same_package_types: &'a [String],
    /// Maximum diagnostics to emit.
    pub max_diagnostics: usize,
}

impl Default for LocalAnalysisContext<'_> {
    fn default() -> Self {
        Self {
            language: SourceLanguageKind::Unknown,
            same_package_types: &[],
            max_diagnostics: DEFAULT_MAX_LOCAL_DIAGNOSTICS,
        }
    }
}

/// Returns `true` when byte ranges `a` and `b` overlap (or coincide when zero-width).
#[must_use]
pub const fn diagnostic_ranges_overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
    if a.start == a.end && b.start == b.end {
        return a.start == b.start;
    }
    if a.start == a.end {
        return a.start >= b.start && a.start <= b.end;
    }
    if b.start == b.end {
        return b.start >= a.start && b.start <= a.end;
    }
    a.start < b.end && b.start < a.end
}

/// Merges diagnostics from all tiers using `Build` + `Lsp` > `LocalSemantic` > `LocalSyntax`
/// precedence and deduplicates identical `(line, col_or_range, message)` entries.
///
/// - `LocalSyntax` parse errors are always retained until fixed.
/// - When `lsp_clean_on_current_revision` is `true` (e.g. `jdt.ls` reported 0 errors on the exact
///   current buffer revision), all `LocalSemantic` entries are suppressed.
/// - Otherwise, `LocalSemantic` entries overlapping any `Lsp` or `Build` diagnostic are suppressed.
#[must_use]
pub fn merge_document_diagnostics(
    local_syntax: &[EditorDiagnostic],
    local_semantic: &[EditorDiagnostic],
    lsp: &[EditorDiagnostic],
    lsp_clean_on_current_revision: bool,
    build: &[EditorDiagnostic],
) -> Vec<EditorDiagnostic> {
    let mut merged =
        Vec::with_capacity(local_syntax.len() + local_semantic.len() + lsp.len() + build.len());

    merged.extend(local_syntax.iter().cloned());

    // Authoritative LSP & Build entries, deduplicated across (line, col/range, message) with
    // LSP taking precedence over identical Build entries.
    let mut authoritative: Vec<EditorDiagnostic> = Vec::with_capacity(lsp.len() + build.len());
    authoritative.extend(lsp.iter().cloned());
    for b in build {
        let duplicate = authoritative.iter().any(|existing| {
            existing.line == b.line
                && existing.message == b.message
                && (existing.col == b.col || diagnostic_ranges_overlap(&existing.range, &b.range))
        });
        if !duplicate {
            authoritative.push(b.clone());
        }
    }

    if !lsp_clean_on_current_revision {
        for sem in local_semantic {
            let shadowed = authoritative.iter().any(|auth| {
                if !sem.range.is_empty() && !auth.range.is_empty() {
                    diagnostic_ranges_overlap(&sem.range, &auth.range)
                } else {
                    sem.line == auth.line && (sem.col == auth.col || auth.range.is_empty())
                }
            });
            if !shadowed {
                merged.push(sem.clone());
            }
        }
    }

    merged.extend(authoritative);
    merged.sort_by(|a, b| {
        a.range
            .start
            .cmp(&b.range.start)
            .then_with(|| a.range.end.cmp(&b.range.end))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.col.cmp(&b.col))
            .then_with(|| a.severity.cmp(&b.severity))
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.message.cmp(&b.message))
    });
    merged.dedup_by(|a, b| {
        a.line == b.line && a.message == b.message && a.source == b.source && a.range == b.range
    });
    merged
}

/// Runs fast (`< 15 ms`) zero-`jdt.ls` local unresolved-symbol analysis on Java or Kotlin `text`.
///
/// Returns an empty vector for unsupported languages or when `max_diagnostics == 0`.
#[must_use]
pub fn analyze_local_diagnostics(
    text: &str,
    ctx: &LocalAnalysisContext<'_>,
    resolver: &dyn SymbolTypeResolver,
) -> Vec<EditorDiagnostic> {
    if !matches!(
        ctx.language,
        SourceLanguageKind::Java | SourceLanguageKind::Kotlin
    ) || ctx.max_diagnostics == 0
        || text.is_empty()
    {
        return Vec::new();
    }

    let (package_name, imports) = parse_package_and_imports(text, ctx.language);
    let tokens = tokenize_source(text);
    if tokens.is_empty() {
        return Vec::new();
    }

    let summary = collect_file_declarations(text, &tokens, ctx.language);
    let mut analyzer = LocalSymbolAnalyzer {
        text,
        tokens: &tokens,
        language: ctx.language,
        package_name,
        imports,
        same_package_types: ctx.same_package_types,
        summary,
        resolver,
        max_diagnostics: ctx.max_diagnostics,
        out: Vec::new(),
        uses_lombok: false,
        has_lombok_log: false,
        lambda_params: collect_lambda_param_names(text, &tokens),
        declared_names: collect_declared_names(text, &tokens, ctx.language),
    };
    analyzer.uses_lombok = analyzer
        .imports
        .iter()
        .any(|imp| imp.path.starts_with("lombok."));
    analyzer.has_lombok_log = tokens.windows(2).any(|pair| {
        pair[0].kind == TokKind::At
            && pair[1].kind == TokKind::Ident
            && LOMBOK_LOG_ANNOTATIONS.contains(&pair[1].text(text))
    });
    analyzer.analyze();
    analyzer.out
}

// ---------------------------------------------------------------------------
// Tokenizer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Ident,
    Number,
    StringLit,
    CharLit,
    Dot,
    ColonColon,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LAngle,
    RAngle,
    Semi,
    Comma,
    Colon,
    At,
    Eq,
    EqEq,
    Arrow,
    Question,
    Other,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    range: Range<usize>,
    line: usize,
    col: usize,
}

impl Token {
    fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.range.clone()]
    }
}

fn tokenize_source(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::with_capacity(len / 8 + 16);
    let mut i = 0usize;
    let mut line = 1usize;
    let mut line_start = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            line_start = i;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if let Some(next_i) = try_skip_comment(bytes, i, &mut line, &mut line_start) {
            i = next_i;
            continue;
        }
        let col = i - line_start + 1;
        if let Some((tok, next_i)) =
            try_lex_literal_or_ident(src, bytes, i, &mut line, &mut line_start, col)
        {
            tokens.push(tok);
            i = next_i;
            continue;
        }
        let (tok, next_i) = lex_operator_or_punct(src, bytes, i, line, col);
        tokens.push(tok);
        i = next_i;
    }

    tokens
}

fn try_skip_comment(
    bytes: &[u8],
    mut i: usize,
    line: &mut usize,
    line_start: &mut usize,
) -> Option<usize> {
    let len = bytes.len();
    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
        i += 2;
        while i < len && bytes[i] != b'\n' {
            i += 1;
        }
        return Some(i);
    }
    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
        i += 2;
        while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
            if bytes[i] == b'\n' {
                *line += 1;
                *line_start = i + 1;
            }
            i += 1;
        }
        return Some((i + 2).min(len));
    }
    None
}

fn try_lex_literal_or_ident(
    src: &str,
    bytes: &[u8],
    i: usize,
    line: &mut usize,
    line_start: &mut usize,
    col: usize,
) -> Option<(Token, usize)> {
    if bytes[i..].starts_with(b"\"\"\"") {
        return Some(lex_triple_quoted_string(bytes, i, line, line_start, col));
    }
    let b = bytes[i];
    if b == b'"' || b == b'\'' {
        return Some(lex_quoted_literal(bytes, i, *line, col));
    }
    if b.is_ascii_digit() {
        return Some(lex_number_literal(bytes, i, *line, col));
    }
    lex_ident_token(src, i, *line, col)
}

fn lex_triple_quoted_string(
    bytes: &[u8],
    mut i: usize,
    line: &mut usize,
    line_start: &mut usize,
    col: usize,
) -> (Token, usize) {
    let len = bytes.len();
    let start = i;
    let tok_line = *line;
    i += 3;
    while i < len {
        if bytes[i..].starts_with(b"\"\"\"") {
            i += 3;
            break;
        }
        if bytes[i] == b'\\' && i + 1 < len {
            if bytes[i + 1] == b'\n' {
                *line += 1;
                *line_start = i + 2;
            }
            i += 2;
            continue;
        }
        if bytes[i] == b'\n' {
            *line += 1;
            *line_start = i + 1;
        }
        i += 1;
    }
    (
        Token {
            kind: TokKind::StringLit,
            range: start..i,
            line: tok_line,
            col,
        },
        i,
    )
}

fn lex_quoted_literal(bytes: &[u8], mut i: usize, line: usize, col: usize) -> (Token, usize) {
    let len = bytes.len();
    let quote = bytes[i];
    let kind = if quote == b'"' {
        TokKind::StringLit
    } else {
        TokKind::CharLit
    };
    let start = i;
    i += 1;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if bytes[i] == quote || bytes[i] == b'\n' {
            if bytes[i] == quote {
                i += 1;
            }
            break;
        }
        i += 1;
    }
    (
        Token {
            kind,
            range: start..i,
            line,
            col,
        },
        i,
    )
}

fn lex_number_literal(bytes: &[u8], mut i: usize, line: usize, col: usize) -> (Token, usize) {
    let len = bytes.len();
    let start = i;
    i += 1;
    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
        if bytes[i] == b'.' && bytes.get(i + 1).is_some_and(|n| !n.is_ascii_digit()) {
            break;
        }
        i += 1;
    }
    (
        Token {
            kind: TokKind::Number,
            range: start..i,
            line,
            col,
        },
        i,
    )
}

fn lex_ident_token(src: &str, mut i: usize, line: usize, col: usize) -> Option<(Token, usize)> {
    let ch = src[i..].chars().next()?;
    if !is_ident_start(ch) {
        return None;
    }
    let start = i;
    i += ch.len_utf8();
    while let Some(next) = src[i..].chars().next() {
        if is_ident_char(next) {
            i += next.len_utf8();
        } else {
            break;
        }
    }
    Some((
        Token {
            kind: TokKind::Ident,
            range: start..i,
            line,
            col,
        },
        i,
    ))
}

fn lex_operator_or_punct(
    src: &str,
    bytes: &[u8],
    i: usize,
    line: usize,
    col: usize,
) -> (Token, usize) {
    if bytes[i..].starts_with(b"::") {
        return (
            Token {
                kind: TokKind::ColonColon,
                range: i..i + 2,
                line,
                col,
            },
            i + 2,
        );
    }
    if bytes[i..].starts_with(b"->") {
        return (
            Token {
                kind: TokKind::Arrow,
                range: i..i + 2,
                line,
                col,
            },
            i + 2,
        );
    }
    if bytes[i..].starts_with(b"==") {
        return (
            Token {
                kind: TokKind::EqEq,
                range: i..i + 2,
                line,
                col,
            },
            i + 2,
        );
    }
    let kind = match bytes[i] {
        b'.' => TokKind::Dot,
        b'{' => TokKind::LBrace,
        b'}' => TokKind::RBrace,
        b'(' => TokKind::LParen,
        b')' => TokKind::RParen,
        b'[' => TokKind::LBracket,
        b']' => TokKind::RBracket,
        b'<' => TokKind::LAngle,
        b'>' => TokKind::RAngle,
        b';' => TokKind::Semi,
        b',' => TokKind::Comma,
        b':' => TokKind::Colon,
        b'@' => TokKind::At,
        b'=' => TokKind::Eq,
        b'?' => TokKind::Question,
        _ => TokKind::Other,
    };
    let char_len = src[i..].chars().next().map_or(1, char::len_utf8);
    (
        Token {
            kind,
            range: i..i + char_len,
            line,
            col,
        },
        i + char_len,
    )
}

// ---------------------------------------------------------------------------
// File declarations pre-pass
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct FileDeclarations {
    types: HashSet<String>,
    type_members: HashMap<String, HashSet<String>>,
    all_declared_members: HashSet<String>,
    type_params: HashSet<String>,
    has_uninspectable_super: HashSet<String>,
    class_supers: HashMap<String, Vec<String>>,
    body_start_tok_idx: usize,
}

fn collect_file_declarations(
    src: &str,
    tokens: &[Token],
    lang: SourceLanguageKind,
) -> FileDeclarations {
    let mut decls = FileDeclarations::default();
    let mut idx = skip_header_tokens(src, tokens);
    decls.body_start_tok_idx = idx;

    let mut class_stack: Vec<(String, usize)> = Vec::new();
    let mut brace_depth = 0usize;
    let mut enum_classes: HashSet<String> = HashSet::new();
    let mut seen_enum_semi: HashSet<String> = HashSet::new();

    while idx < tokens.len() {
        let tok = &tokens[idx];
        match tok.kind {
            TokKind::LBrace => {
                brace_depth += 1;
                idx += 1;
                continue;
            }
            TokKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                while let Some((_, depth)) = class_stack.last() {
                    if brace_depth < *depth {
                        class_stack.pop();
                    } else {
                        break;
                    }
                }
                idx += 1;
                continue;
            }
            TokKind::Semi => {
                if let Some((cls, depth)) = class_stack.last()
                    && brace_depth == *depth
                    && enum_classes.contains(cls)
                {
                    seen_enum_semi.insert(cls.clone());
                }
                idx += 1;
                continue;
            }
            TokKind::Ident => {}
            _ => {
                idx += 1;
                continue;
            }
        }

        let word = tok.text(src);
        let in_class_body = class_stack
            .last()
            .is_some_and(|(_, depth)| brace_depth == *depth);

        if in_class_body
            && let Some((cls, _)) = class_stack.last()
            && enum_classes.contains(cls)
            && !seen_enum_semi.contains(cls)
            && let Some(next) = try_collect_enum_constant(tokens, idx, word, lang, cls, &mut decls)
        {
            idx = next;
            continue;
        }

        if is_type_decl_keyword(word, lang)
            && (word == "interface"
                || !matches!(
                    tokens.get(idx.wrapping_sub(1)).map(|t| t.kind),
                    Some(TokKind::At)
                ))
            && let Some(name_tok) = tokens.get(idx + 1)
            && name_tok.kind == TokKind::Ident
        {
            idx = parse_type_declaration(
                src,
                tokens,
                idx,
                word,
                name_tok.text(src).to_owned(),
                lang,
                &mut decls,
                &mut enum_classes,
                &mut class_stack,
                &mut brace_depth,
            );
            continue;
        }

        if (in_class_body || (lang == SourceLanguageKind::Kotlin && brace_depth == 0))
            && !is_control_keyword(word)
            && let Some((member_name, next_idx)) =
                try_parse_member_declaration(src, tokens, idx, lang, &mut decls.type_params)
        {
            if let Some((cls, _)) = class_stack.last() {
                decls
                    .type_members
                    .entry(cls.clone())
                    .or_default()
                    .insert(member_name.clone());
            }
            decls.all_declared_members.insert(member_name);
            idx = next_idx;
            continue;
        }

        idx += 1;
    }

    decls
}

/// Members every Java/Kotlin enum declares implicitly (`values()`, `name()`, ...).
const ENUM_IMPLICIT_MEMBERS: &[&str] = &[
    "values",
    "valueOf",
    "name",
    "ordinal",
    "compareTo",
    "getDeclaringClass",
    "describeConstable",
    "entries",
];

/// `java.lang.Object` members inherited by every local type.
const OBJECT_MEMBERS: &[&str] = &[
    "toString",
    "equals",
    "hashCode",
    "getClass",
    "notify",
    "notifyAll",
    "wait",
    "clone",
    "finalize",
];

/// Public `java.lang` types, implicitly imported in every Java/Kotlin file, recognised even when
/// no JDK index is available.
const JAVA_LANG_TYPES: &[&str] = &[
    "AbstractMethodError",
    "Appendable",
    "ArithmeticException",
    "ArrayIndexOutOfBoundsException",
    "ArrayStoreException",
    "AssertionError",
    "AutoCloseable",
    "Boolean",
    "BootstrapMethodError",
    "Byte",
    "CharSequence",
    "Character",
    "Class",
    "ClassCastException",
    "ClassCircularityError",
    "ClassFormatError",
    "ClassLoader",
    "ClassNotFoundException",
    "ClassValue",
    "CloneNotSupportedException",
    "Cloneable",
    "Comparable",
    "Deprecated",
    "Double",
    "Enum",
    "EnumConstantNotPresentException",
    "Error",
    "Exception",
    "ExceptionInInitializerError",
    "Float",
    "FunctionalInterface",
    "IllegalAccessError",
    "IllegalAccessException",
    "IllegalArgumentException",
    "IllegalCallerException",
    "IllegalMonitorStateException",
    "IllegalStateException",
    "IllegalThreadStateException",
    "IncompatibleClassChangeError",
    "IndexOutOfBoundsException",
    "InheritableThreadLocal",
    "InstantiationError",
    "InstantiationException",
    "Integer",
    "InternalError",
    "InterruptedException",
    "Iterable",
    "LayerInstantiationException",
    "LinkageError",
    "Long",
    "MatchException",
    "Math",
    "Module",
    "ModuleLayer",
    "NegativeArraySizeException",
    "NoClassDefFoundError",
    "NoSuchFieldError",
    "NoSuchFieldException",
    "NoSuchMethodError",
    "NoSuchMethodException",
    "NullPointerException",
    "Number",
    "NumberFormatException",
    "Object",
    "OutOfMemoryError",
    "Override",
    "Package",
    "Process",
    "ProcessBuilder",
    "ProcessHandle",
    "Readable",
    "Record",
    "ReflectiveOperationException",
    "Runnable",
    "Runtime",
    "RuntimeException",
    "RuntimePermission",
    "SafeVarargs",
    "ScopedValue",
    "SecurityException",
    "SecurityManager",
    "Short",
    "StackOverflowError",
    "StackTraceElement",
    "StackWalker",
    "StrictMath",
    "String",
    "StringBuffer",
    "StringBuilder",
    "StringIndexOutOfBoundsException",
    "StringTemplate",
    "SuppressWarnings",
    "System",
    "Thread",
    "ThreadDeath",
    "ThreadGroup",
    "ThreadLocal",
    "Throwable",
    "TypeNotPresentException",
    "UnknownError",
    "UnsatisfiedLinkError",
    "UnsupportedClassVersionError",
    "UnsupportedOperationException",
    "VerifyError",
    "VirtualMachineError",
    "Void",
    "WrongThreadException",
];

/// Lombok logger annotations that inject a `log` field.
const LOMBOK_LOG_ANNOTATIONS: &[&str] = &[
    "Slf4j",
    "XSlf4j",
    "Log",
    "Log4j",
    "Log4j2",
    "CommonsLog",
    "JBossLog",
    "Flogger",
    "CustomLog",
];

fn try_collect_enum_constant(
    tokens: &[Token],
    idx: usize,
    word: &str,
    lang: SourceLanguageKind,
    cls: &str,
    decls: &mut FileDeclarations,
) -> Option<usize> {
    if is_decl_modifier_or_kw(word, lang) {
        return None;
    }
    if !matches!(
        tokens.get(idx + 1).map(|t| t.kind),
        Some(TokKind::Comma | TokKind::LParen | TokKind::Semi | TokKind::RBrace | TokKind::LBrace)
    ) {
        return None;
    }
    decls
        .type_members
        .entry(cls.to_owned())
        .or_default()
        .insert(word.to_owned());
    decls.all_declared_members.insert(word.to_owned());
    Some(skip_balanced_after_enum_const(tokens, idx + 1))
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal helper sharing FileDeclarations parse state"
)]
fn parse_type_declaration(
    src: &str,
    tokens: &[Token],
    idx: usize,
    kw: &str,
    type_name: String,
    lang: SourceLanguageKind,
    decls: &mut FileDeclarations,
    enum_classes: &mut HashSet<String>,
    class_stack: &mut Vec<(String, usize)>,
    brace_depth: &mut usize,
) -> usize {
    decls.types.insert(type_name.clone());
    decls.type_members.entry(type_name.clone()).or_default();
    if kw == "enum" {
        enum_classes.insert(type_name.clone());
        let members = decls.type_members.entry(type_name.clone()).or_default();
        for implicit in ENUM_IMPLICIT_MEMBERS {
            members.insert((*implicit).to_owned());
            decls.all_declared_members.insert((*implicit).to_owned());
        }
    }

    let mut scan = idx + 2;
    if tokens.get(scan).is_some_and(|t| t.kind == TokKind::LAngle) {
        scan = collect_angle_type_params(src, tokens, scan, &mut decls.type_params);
    }
    if tokens.get(scan).is_some_and(|t| t.kind == TokKind::LParen) {
        let members = decls.type_members.entry(type_name.clone()).or_default();
        scan = collect_header_member_params(
            src,
            tokens,
            scan,
            lang,
            members,
            &mut decls.all_declared_members,
        );
    }
    let mut supers = Vec::new();
    let mut saw_super_clause = false;
    while scan < tokens.len() && !matches!(tokens[scan].kind, TokKind::LBrace | TokKind::Semi) {
        if tokens[scan].kind == TokKind::Ident {
            let word = tokens[scan].text(src);
            if word == "extends" || word == "implements" {
                saw_super_clause = true;
                scan += 1;
                continue;
            }
            if saw_super_clause && is_capitalized(word) {
                supers.push(word.to_owned());
            }
        } else if lang == SourceLanguageKind::Kotlin && tokens[scan].kind == TokKind::Colon {
            saw_super_clause = true;
        }
        scan += 1;
    }
    if !supers.is_empty() {
        decls.class_supers.insert(type_name.clone(), supers);
    } else if saw_super_clause {
        decls.has_uninspectable_super.insert(type_name.clone());
    }

    if tokens.get(scan).is_some_and(|t| t.kind == TokKind::LBrace) {
        *brace_depth += 1;
        class_stack.push((type_name, *brace_depth));
        return scan + 1;
    }
    scan
}

fn skip_header_tokens(src: &str, tokens: &[Token]) -> usize {
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].kind == TokKind::Ident {
            let w = tokens[i].text(src);
            if w == "package" || w == "import" {
                i += 1;
                while i < tokens.len() {
                    if tokens[i].kind == TokKind::Semi {
                        i += 1;
                        break;
                    }
                    // Kotlin `package` / `import` without semicolon: stop when line changes.
                    let cur_line = tokens[i].line;
                    if tokens.get(i + 1).is_some_and(|next| next.line > cur_line) {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
        }
        break;
    }
    i
}

fn skip_balanced_after_enum_const(tokens: &[Token], mut i: usize) -> usize {
    if tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        i = skip_balanced_parens(tokens, i);
    }
    if tokens.get(i).is_some_and(|t| t.kind == TokKind::LBrace) {
        let mut depth = 1usize;
        i += 1;
        while i < tokens.len() && depth > 0 {
            match tokens[i].kind {
                TokKind::LBrace => depth += 1,
                TokKind::RBrace => depth -= 1,
                _ => {}
            }
            i += 1;
        }
    }
    if tokens.get(i).is_some_and(|t| t.kind == TokKind::Comma) {
        i += 1;
    }
    i
}

fn collect_angle_type_params(
    src: &str,
    tokens: &[Token],
    mut i: usize,
    out: &mut HashSet<String>,
) -> usize {
    if !tokens.get(i).is_some_and(|t| t.kind == TokKind::LAngle) {
        return i;
    }
    let mut depth = 0usize;
    let mut expect_param = true;
    while i < tokens.len() {
        match tokens[i].kind {
            TokKind::LAngle => {
                depth += 1;
                if depth == 1 {
                    expect_param = true;
                }
            }
            TokKind::RAngle => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            TokKind::Comma if depth == 1 => {
                expect_param = true;
            }
            TokKind::Ident if depth == 1 && expect_param => {
                let name = tokens[i].text(src);
                if !matches!(name, "extends" | "super" | "in" | "out" | "reified") {
                    out.insert(name.to_owned());
                    expect_param = false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    i
}

fn collect_header_member_params(
    src: &str,
    tokens: &[Token],
    mut i: usize,
    lang: SourceLanguageKind,
    members: &mut HashSet<String>,
    all_members: &mut HashSet<String>,
) -> usize {
    let end = skip_balanced_parens(tokens, i);
    i += 1;
    let end_inner = end.saturating_sub(1);
    while i < end_inner {
        if tokens[i].kind == TokKind::Ident {
            let next_is_sep = matches!(
                tokens.get(i + 1).map(|t| t.kind),
                Some(TokKind::Comma | TokKind::RParen | TokKind::Colon | TokKind::Eq)
            );
            let name = tokens[i].text(src);
            if next_is_sep && !is_keyword_or_primitive(name, lang) {
                members.insert(name.to_owned());
                all_members.insert(name.to_owned());
            }
        }
        i += 1;
    }
    end
}

fn try_parse_member_declaration(
    src: &str,
    tokens: &[Token],
    mut i: usize,
    lang: SourceLanguageKind,
    type_params: &mut HashSet<String>,
) -> Option<(String, usize)> {
    // Kotlin `fun [Type.]name(...)` or `val/var name`
    if lang == SourceLanguageKind::Kotlin {
        while i < tokens.len()
            && tokens[i].kind == TokKind::Ident
            && is_decl_modifier_or_kw(tokens[i].text(src), lang)
        {
            if matches!(tokens[i].text(src), "fun" | "val" | "var") {
                break;
            }
            i += 1;
        }
        let kw = tokens.get(i)?.text(src);
        if kw == "fun" {
            let mut j = i + 1;
            if tokens.get(j).is_some_and(|t| t.kind == TokKind::LAngle) {
                j = collect_angle_type_params(src, tokens, j, type_params);
            }
            // Handle extension functions `fun Receiver.name(`
            while tokens.get(j).is_some_and(|t| t.kind == TokKind::Ident) {
                if tokens.get(j + 1).is_some_and(|t| t.kind == TokKind::Dot) {
                    j += 2;
                } else if tokens
                    .get(j + 1)
                    .is_some_and(|t| t.kind == TokKind::LParen || t.kind == TokKind::LAngle)
                {
                    return Some((tokens[j].text(src).to_owned(), j + 1));
                } else {
                    break;
                }
            }
            return None;
        }
        if kw == "val" || kw == "var" {
            let name_tok = tokens.get(i + 1)?;
            if name_tok.kind == TokKind::Ident {
                return Some((name_tok.text(src).to_owned(), i + 2));
            }
            return None;
        }
        return None;
    }

    // Java: skip modifiers and optional `<T>`
    let start_line = tokens[i].line;
    let mut j = i;
    while j < tokens.len() {
        match tokens[j].kind {
            TokKind::At => {
                j += 1;
                if tokens.get(j).is_some_and(|t| t.kind == TokKind::Ident) {
                    j += 1;
                }
                if tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) {
                    j = skip_balanced_parens(tokens, j);
                }
            }
            TokKind::Ident if is_java_modifier(tokens[j].text(src)) => {
                j += 1;
            }
            TokKind::LAngle => {
                j = collect_angle_type_params(src, tokens, j, type_params);
            }
            _ => break,
        }
    }
    if j >= tokens.len() || tokens[j].kind != TokKind::Ident {
        return None;
    }
    // Constructor: `Name(...)`
    if tokens.get(j + 1).is_some_and(|t| t.kind == TokKind::LParen) {
        return Some((tokens[j].text(src).to_owned(), j + 1));
    }
    // Type [generics] [[]] name (`(` | `=` | `;` | `,`)
    let mut k = j + 1;
    // Qualified type `a.b.Type`
    while tokens.get(k).is_some_and(|t| t.kind == TokKind::Dot)
        && tokens.get(k + 1).is_some_and(|t| t.kind == TokKind::Ident)
    {
        k += 2;
    }
    if tokens.get(k).is_some_and(|t| t.kind == TokKind::LAngle) {
        k = skip_balanced_angles(tokens, k);
    }
    while tokens.get(k).is_some_and(|t| t.kind == TokKind::LBracket)
        && tokens
            .get(k + 1)
            .is_some_and(|t| t.kind == TokKind::RBracket)
    {
        k += 2;
    }
    let name_tok = tokens.get(k)?;
    if name_tok.kind != TokKind::Ident || name_tok.line > start_line + 3 {
        return None;
    }
    let after = tokens.get(k + 1).map(|t| t.kind);
    if matches!(
        after,
        Some(TokKind::LParen | TokKind::Eq | TokKind::Semi | TokKind::Comma)
    ) {
        let name = name_tok.text(src);
        if !is_keyword_or_primitive(name, lang) {
            return Some((name.to_owned(), k + 1));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Scope-aware Pass 2 analyzer
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ScopeFrame {
    vars: HashMap<String, Option<String>>,
    type_params: HashSet<String>,
    enclosing_class: Option<String>,
}

struct LocalSymbolAnalyzer<'a> {
    text: &'a str,
    tokens: &'a [Token],
    language: SourceLanguageKind,
    package_name: Option<String>,
    imports: Vec<ImportEntry>,
    same_package_types: &'a [String],
    summary: FileDeclarations,
    resolver: &'a dyn SymbolTypeResolver,
    max_diagnostics: usize,
    out: Vec<EditorDiagnostic>,
    /// File uses Lombok, whose generated members (`getX()`, `builder()`) are invisible here.
    uses_lombok: bool,
    /// File has a Lombok logger annotation injecting `log`.
    has_lombok_log: bool,
    /// Every lambda parameter name declared anywhere in the file (`x ->`, `(a, b) ->`).
    lambda_params: HashSet<String>,
    /// Coarse file-wide set of names seen in any declaring position (safety net for the
    /// structural scope tracker).
    declared_names: HashSet<String>,
}

struct AnalyzeState {
    scopes: Vec<ScopeFrame>,
    pending_brace_vars: Vec<(String, Option<String>)>,
    pending_brace_class: Option<String>,
    paren_stack: Vec<bool>,
    in_type_header: bool,
}

impl LocalSymbolAnalyzer<'_> {
    fn analyze(&mut self) {
        let mut st = AnalyzeState {
            scopes: vec![ScopeFrame {
                vars: HashMap::new(),
                type_params: self.summary.type_params.clone(),
                enclosing_class: None,
            }],
            pending_brace_vars: Vec::new(),
            pending_brace_class: None,
            paren_stack: Vec::new(),
            in_type_header: false,
        };
        let mut idx = self.summary.body_start_tok_idx;

        while idx < self.tokens.len() && self.out.len() < self.max_diagnostics {
            let tok = &self.tokens[idx];
            if tok.kind != TokKind::Ident {
                idx = self.advance_non_ident(idx, &mut st);
                continue;
            }
            if let Some(next) = self.try_handle_decl_or_skip(idx, &mut st) {
                idx = next;
                continue;
            }
            idx = self.analyze_identifier_or_chain(idx, &st.scopes);
        }
    }

    fn advance_non_ident(&self, idx: usize, st: &mut AnalyzeState) -> usize {
        match self.tokens[idx].kind {
            TokKind::LBrace => {
                let mut frame = ScopeFrame {
                    vars: HashMap::new(),
                    type_params: HashSet::new(),
                    enclosing_class: st.pending_brace_class.take(),
                };
                for (name, ty) in st.pending_brace_vars.drain(..) {
                    frame.vars.insert(name, ty);
                }
                collect_kotlin_lambda_params(
                    self.text,
                    self.tokens,
                    idx + 1,
                    self.language,
                    &mut frame.vars,
                );
                st.scopes.push(frame);
                st.in_type_header = false;
                idx + 1
            }
            TokKind::RBrace => {
                if st.scopes.len() > 1 {
                    st.scopes.pop();
                }
                st.pending_brace_vars.clear();
                st.pending_brace_class = None;
                idx + 1
            }
            TokKind::LParen => {
                let is_ann = matches!(
                    self.tokens.get(idx.wrapping_sub(1)).map(|t| t.kind),
                    Some(TokKind::Ident)
                ) && matches!(
                    self.tokens.get(idx.wrapping_sub(2)).map(|t| t.kind),
                    Some(TokKind::At)
                );
                st.paren_stack.push(is_ann);
                idx + 1
            }
            TokKind::RParen => {
                st.paren_stack.pop();
                idx + 1
            }
            TokKind::Semi => {
                st.pending_brace_vars.clear();
                st.in_type_header = false;
                idx + 1
            }
            TokKind::At
                if self
                    .tokens
                    .get(idx + 1)
                    .is_some_and(|t| t.kind == TokKind::Ident) =>
            {
                idx + 2
            }
            _ => idx + 1,
        }
    }

    fn try_handle_decl_or_skip(&mut self, idx: usize, st: &mut AnalyzeState) -> Option<usize> {
        if let Some(next) = self.try_handle_control_or_label(idx, st) {
            return Some(next);
        }
        self.try_handle_var_or_method_decl(idx, st)
    }

    fn try_handle_control_or_label(&mut self, idx: usize, st: &mut AnalyzeState) -> Option<usize> {
        let tok = &self.tokens[idx];
        let word = tok.text(self.text);

        if is_type_decl_keyword(word, self.language)
            && let Some(name_tok) = self.tokens.get(idx + 1)
            && name_tok.kind == TokKind::Ident
        {
            st.pending_brace_class = Some(name_tok.text(self.text).to_owned());
            st.in_type_header = true;
            let next = idx + 2;
            if self
                .tokens
                .get(next)
                .is_some_and(|t| t.kind == TokKind::LParen)
            {
                collect_paren_decl_params(
                    self.text,
                    self.tokens,
                    next,
                    self.language,
                    &mut st.pending_brace_vars,
                );
            }
            return Some(next);
        }

        if st.in_type_header {
            if is_capitalized(word) && !is_keyword_or_primitive(word, self.language) {
                self.check_type_ref(tok, &st.scopes);
            }
            return Some(idx + 1);
        }

        let in_ann_or_kt_parens = st.paren_stack.last().copied().unwrap_or(false)
            || (self.language == SourceLanguageKind::Kotlin && !st.paren_stack.is_empty());
        if in_ann_or_kt_parens
            && self
                .tokens
                .get(idx + 1)
                .is_some_and(|t| t.kind == TokKind::Eq)
        {
            return Some(idx + 1);
        }

        if matches!(
            self.tokens.get(idx.wrapping_sub(1)).map(|t| t.kind),
            Some(TokKind::Ident)
        ) && matches!(self.tokens[idx - 1].text(self.text), "break" | "continue")
        {
            return Some(idx + 1);
        }
        if self
            .tokens
            .get(idx + 1)
            .is_some_and(|t| t.kind == TokKind::Colon)
            && !matches!(
                self.tokens.get(idx.wrapping_sub(1)).map(|t| t.kind),
                Some(TokKind::Question)
            )
            && st.paren_stack.is_empty()
        {
            return Some(idx + 1);
        }
        if self
            .tokens
            .get(idx.wrapping_sub(1))
            .is_some_and(|t| t.kind == TokKind::Ident && t.text(self.text) == "case")
            && matches!(
                self.tokens.get(idx + 1).map(|t| t.kind),
                Some(TokKind::Colon | TokKind::Arrow | TokKind::Comma)
            )
        {
            return Some(idx + 1);
        }
        None
    }

    fn try_handle_var_or_method_decl(
        &mut self,
        idx: usize,
        st: &mut AnalyzeState,
    ) -> Option<usize> {
        let tok = &self.tokens[idx];
        let word = tok.text(self.text);

        if matches!(word, "for" | "catch" | "try")
            && self
                .tokens
                .get(idx + 1)
                .is_some_and(|t| t.kind == TokKind::LParen)
        {
            collect_paren_decl_params(
                self.text,
                self.tokens,
                idx + 1,
                self.language,
                &mut st.pending_brace_vars,
            );
            if let Some(cur) = st.scopes.last_mut() {
                for (n, t) in &st.pending_brace_vars {
                    cur.vars.insert(n.clone(), t.clone());
                }
            }
            return Some(idx + 1);
        }

        if self
            .tokens
            .get(idx + 1)
            .is_some_and(|t| t.kind == TokKind::Arrow)
        {
            if let Some(cur) = st.scopes.last_mut() {
                cur.vars.insert(word.to_owned(), None);
            }
            st.pending_brace_vars.push((word.to_owned(), None));
            return Some(idx + 2);
        }

        if word == "instanceof"
            && let Some(ty_tok) = self.tokens.get(idx + 1)
            && ty_tok.kind == TokKind::Ident
        {
            self.check_type_ref(ty_tok, &st.scopes);
            if let Some(var_tok) = self.tokens.get(idx + 2)
                && var_tok.kind == TokKind::Ident
                && !is_keyword_or_primitive(var_tok.text(self.text), self.language)
                && let Some(cur) = st.scopes.last_mut()
            {
                cur.vars.insert(
                    var_tok.text(self.text).to_owned(),
                    Some(ty_tok.text(self.text).to_owned()),
                );
            }
            return Some(idx + 2);
        }

        if self.language == SourceLanguageKind::Kotlin
            && matches!(word, "val" | "var")
            && let Some(next) = self.try_handle_kotlin_var(idx, st)
        {
            return Some(next);
        }

        if is_method_header_at(self.text, self.tokens, idx, self.language)
            && let Some(lparen) = find_method_lparen(self.tokens, idx)
        {
            collect_paren_decl_params(
                self.text,
                self.tokens,
                lparen,
                self.language,
                &mut st.pending_brace_vars,
            );
            if is_capitalized(word) && !is_keyword_or_primitive(word, self.language) {
                self.check_type_ref(tok, &st.scopes);
            }
            return Some(skip_balanced_parens(self.tokens, lparen));
        }

        if self.language == SourceLanguageKind::Java
            && let Some((var_name, var_ty, name_idx)) =
                try_parse_java_local_var(self.text, self.tokens, idx)
        {
            if let Some(ty_str) = var_ty.as_deref()
                && is_capitalized(ty_str)
            {
                self.check_type_ref(tok, &st.scopes);
            }
            if let Some(cur) = st.scopes.last_mut() {
                cur.vars.insert(var_name, var_ty);
            }
            return Some(name_idx + 1);
        }

        if is_keyword_or_primitive(word, self.language) {
            return Some(idx + 1);
        }

        if self
            .tokens
            .get(idx.wrapping_sub(1))
            .is_some_and(|t| t.kind == TokKind::Ident && t.text(self.text) == "new")
        {
            self.check_type_ref(tok, &st.scopes);
            return Some(self.skip_dotted_chain_after(idx, Some(word.to_owned()), &st.scopes));
        }

        None
    }

    fn try_handle_kotlin_var(&mut self, idx: usize, st: &mut AnalyzeState) -> Option<usize> {
        let name_tok = self.tokens.get(idx + 1)?;
        if name_tok.kind != TokKind::Ident {
            return None;
        }
        let mut ty_name = None;
        let mut advance = 2;
        if self
            .tokens
            .get(idx + 2)
            .is_some_and(|t| t.kind == TokKind::Colon)
            && let Some(ty_tok) = self.tokens.get(idx + 3)
            && ty_tok.kind == TokKind::Ident
        {
            let ty = ty_tok.text(self.text).to_owned();
            self.check_type_ref(ty_tok, &st.scopes);
            ty_name = Some(ty);
            advance = 4;
        }
        if let Some(cur) = st.scopes.last_mut() {
            cur.vars
                .insert(name_tok.text(self.text).to_owned(), ty_name);
        }
        Some(idx + advance)
    }

    fn analyze_identifier_or_chain(&mut self, idx: usize, scopes: &[ScopeFrame]) -> usize {
        let tok = &self.tokens[idx];
        let root = tok.text(self.text);

        // If preceded by `.` or `::` directly (shouldn't happen unless skipped), advance.
        if matches!(
            self.tokens.get(idx.wrapping_sub(1)).map(|t| t.kind),
            Some(TokKind::Dot | TokKind::ColonColon)
        ) {
            return idx + 1;
        }

        // Check if this starts a qualified FQCN like `java.util.Objects`
        if let Some((fqcn_end_idx, resolved_fqcn)) = self.try_match_qualified_type(idx) {
            return self.check_chain_members(fqcn_end_idx, Some(resolved_fqcn), true, scopes);
        }

        // Look up `root` in local variables, enclosing class members, static imports, types.
        if let ScopeVarLookup::Found(local_ty) = lookup_var_in_scopes(root, scopes) {
            let resolved_fqcn = local_ty.as_deref().and_then(|t| self.resolve_type_fqcn(t));
            return self.check_chain_members(idx + 1, resolved_fqcn, false, scopes);
        }

        // Enclosing class member (method or field) or Kotlin stdlib
        if self.is_known_enclosing_member(root, scopes) || self.is_known_static_import(root) {
            return self.skip_unknown_chain(idx + 1);
        }

        // Kotlin top-level stdlib functions (`println`, `listOf`, etc.)
        if self.language == SourceLanguageKind::Kotlin && is_kotlin_builtin_symbol(root) {
            return self.skip_unknown_chain(idx + 1);
        }

        // `java.lang.Object` methods (`toString`, `equals`, etc.) when called unqualified
        if matches!(
            root,
            "toString" | "equals" | "hashCode" | "getClass" | "notify" | "notifyAll" | "wait"
        ) && self
            .tokens
            .get(idx + 1)
            .is_some_and(|t| t.kind == TokKind::LParen)
        {
            return idx + 1;
        }

        // Known type name (`Objects`, `String`, `OrderService`, `<T>`)
        if let Some(fqcn) = self.resolve_type_fqcn(root) {
            return self.check_chain_members(idx + 1, Some(fqcn), true, scopes);
        }
        if is_type_param_in_scopes(root, scopes) || self.summary.types.contains(root) {
            return self.skip_unknown_chain(idx + 1);
        }

        // Lambda parameter list `(a, b) -> ...` (before seeing `->`): skip flagging `a` / `b`
        if self.lambda_params.contains(root)
            || self.declared_names.contains(root)
            || is_annotation_named_arg(self.tokens, idx)
            || is_inside_arrow_lambda_params(self.tokens, idx)
        {
            return idx + 1;
        }

        // If enclosing class has an uninspectable superclass or `import static ...*`, avoid false
        // positives on unqualified symbols.
        if !self.is_dotted_at(idx)
            && (self.enclosing_has_uninspectable_super(scopes) || self.has_static_wildcard_import())
        {
            return idx + 1;
        }

        // If `root` is lowercase followed by `.` and looks like an unindexed package path
        // (`org.example.Foo` where resolver doesn't have dependency jars loaded), don't flag
        // intermediate package identifiers as unresolved.
        if !is_capitalized(root) && looks_like_package_qualified_type(self.text, self.tokens, idx) {
            return self.skip_unknown_chain(idx + 1);
        }

        if !self.may_flag_unresolved(root) {
            return self.skip_unknown_chain(idx + 1);
        }

        // Unresolved symbol!
        let is_call = self
            .tokens
            .get(idx + 1)
            .is_some_and(|t| t.kind == TokKind::LParen);
        let kind = if is_call {
            DiagnosticHighlightKind::Both
        } else {
            DiagnosticHighlightKind::UnresolvedSymbol
        };
        let message = format!("Cannot resolve symbol '{root}'");
        self.push_diag(tok, kind, message);

        self.skip_unknown_chain(idx + 1)
    }

    fn check_chain_members(
        &mut self,
        mut idx: usize,
        mut owner_fqcn: Option<String>,
        mut static_only: bool,
        _scopes: &[ScopeFrame],
    ) -> usize {
        while idx + 1 < self.tokens.len() && self.out.len() < self.max_diagnostics {
            let sep = self.tokens[idx].kind;
            if !matches!(sep, TokKind::Dot | TokKind::ColonColon) {
                break;
            }
            let member_tok = &self.tokens[idx + 1];
            if member_tok.kind != TokKind::Ident {
                break;
            }
            let member = member_tok.text(self.text);

            // Built-in pseudo-members always valid in Java/Kotlin
            if matches!(member, "class" | "this" | "super" | "new") {
                owner_fqcn = None;
                idx += 2;
                continue;
            }

            if let Some(ref fqcn) = owner_fqcn {
                if let Some(exists) =
                    self.check_member_exists(fqcn, member, static_only, sep == TokKind::ColonColon)
                {
                    if !exists {
                        self.push_diag(
                            member_tok,
                            DiagnosticHighlightKind::Both,
                            format!(
                                "Cannot resolve symbol '{member}' in '{}'",
                                fqcn.rsplit('.').next().unwrap_or(fqcn)
                            ),
                        );
                    }
                }
            }

            // Advance past optional `(...)` call arguments; downstream chained calls have unknown
            // receiver type unless we track return types, so stop member-checking after the first
            // call to keep zero false positives.
            idx += 2;
            if self
                .tokens
                .get(idx)
                .is_some_and(|t| t.kind == TokKind::LParen)
            {
                break;
            }
            owner_fqcn = None;
            static_only = false;
        }
        idx
    }

    fn skip_dotted_chain_after(
        &mut self,
        idx: usize,
        owner_type: Option<String>,
        scopes: &[ScopeFrame],
    ) -> usize {
        let fqcn = owner_type.and_then(|t| self.resolve_type_fqcn(&t));
        self.check_chain_members(idx + 1, fqcn, true, scopes)
    }

    fn skip_unknown_chain(&self, mut idx: usize) -> usize {
        while idx + 1 < self.tokens.len()
            && matches!(self.tokens[idx].kind, TokKind::Dot | TokKind::ColonColon)
            && self.tokens[idx + 1].kind == TokKind::Ident
        {
            idx += 2;
            if self
                .tokens
                .get(idx)
                .is_some_and(|t| t.kind == TokKind::LParen)
            {
                break;
            }
        }
        idx
    }

    fn is_dotted_at(&self, idx: usize) -> bool {
        self.tokens
            .get(idx + 1)
            .is_some_and(|t| matches!(t.kind, TokKind::Dot | TokKind::ColonColon))
    }

    fn check_type_ref(&mut self, tok: &Token, scopes: &[ScopeFrame]) {
        let name = tok.text(self.text);
        // `Outer.Inner` qualified type: the nested member cannot be checked lexically.
        if self.text[..tok.range.start.min(self.text.len())]
            .trim_end()
            .ends_with('.')
        {
            return;
        }
        if is_keyword_or_primitive(name, self.language)
            || is_type_param_in_scopes(name, scopes)
            || self.summary.types.contains(name)
            || self.resolve_type_fqcn(name).is_some()
            || self.is_known_static_import(name)
            || self.lambda_params.contains(name)
            || self.declared_names.contains(name)
            || !self.may_flag_unresolved(name)
        {
            return;
        }
        self.push_diag(
            tok,
            DiagnosticHighlightKind::UnresolvedSymbol,
            format!("Cannot resolve symbol '{name}'"),
        );
    }

    fn try_match_qualified_type(&self, start_idx: usize) -> Option<(usize, String)> {
        let mut idx = start_idx;
        let mut buf = self.tokens[idx].text(self.text).to_owned();
        let mut last_type: Option<(usize, String)> = None;
        while idx + 2 < self.tokens.len()
            && self.tokens[idx + 1].kind == TokKind::Dot
            && self.tokens[idx + 2].kind == TokKind::Ident
        {
            buf.push('.');
            let seg = self.tokens[idx + 2].text(self.text);
            buf.push_str(seg);
            idx += 2;
            if is_capitalized(seg) && (self.resolver.has_type(&buf) || has_builtin_jdk_type(&buf)) {
                last_type = Some((idx + 1, buf.clone()));
            }
        }
        last_type
    }

    fn resolve_type_fqcn(&self, simple: &str) -> Option<String> {
        if self.summary.types.contains(simple) {
            return Some(match &self.package_name {
                Some(pkg) if !pkg.is_empty() => format!("{pkg}.{simple}"),
                _ => simple.to_owned(),
            });
        }
        if self.same_package_types.iter().any(|t| t == simple)
            || self
                .resolver
                .has_workspace_type(self.package_name.as_deref(), simple)
        {
            return Some(match &self.package_name {
                Some(pkg) if !pkg.is_empty() => format!("{pkg}.{simple}"),
                _ => simple.to_owned(),
            });
        }
        for imp in &self.imports {
            if !imp.is_static && imp.local_name() == Some(simple) {
                return Some(imp.path.clone());
            }
        }
        for imp in &self.imports {
            if !imp.is_static && imp.is_wildcard {
                let pkg = imp.path.trim_end_matches(".*");
                if self.resolver.has_type_in_package(pkg, simple) {
                    return Some(format!("{pkg}.{simple}"));
                }
            }
        }
        if let Some(pkg) = self.package_name.as_deref()
            && !pkg.is_empty()
            && self.resolver.has_type_in_package(pkg, simple)
        {
            return Some(format!("{pkg}.{simple}"));
        }
        let java_lang = format!("java.lang.{simple}");
        if JAVA_LANG_TYPES.contains(&simple)
            || self.resolver.has_type(&java_lang)
            || has_builtin_jdk_type(&java_lang)
        {
            return Some(java_lang);
        }
        if let Some(builtin) = resolve_builtin_jdk_fqcn(simple, &self.imports)
            && builtin.starts_with("java.lang.")
        {
            return Some(builtin);
        }
        if self.language == SourceLanguageKind::Kotlin && is_kotlin_builtin_type(simple) {
            return Some(format!("kotlin.{simple}"));
        }
        None
    }

    fn check_member_exists(
        &self,
        owner_fqcn: &str,
        member: &str,
        static_only: bool,
        allow_instance_or_static: bool,
    ) -> Option<bool> {
        // Local file class members
        let simple = owner_fqcn.rsplit('.').next().unwrap_or(owner_fqcn);
        if let Some(members) = self.summary.type_members.get(simple) {
            if members.contains(member) || OBJECT_MEMBERS.contains(&member) {
                return Some(true);
            }
            // Kotlin extensions/companions and Lombok-generated members are invisible to a
            // lexical scan: never claim a local member is missing there.
            if self.language == SourceLanguageKind::Kotlin || self.uses_lombok {
                return None;
            }
            if !self.summary.has_uninspectable_super.contains(simple) {
                if let Some(supers) = self.summary.class_supers.get(simple) {
                    for sup in supers {
                        if let Some(sup_fqcn) = self.resolve_type_fqcn(sup)
                            && self.resolver.has_member_on_type(&sup_fqcn, member, false)
                                == Some(true)
                        {
                            return Some(true);
                        }
                    }
                    // If any super is uninspectable, stay conservative.
                    for sup in supers {
                        let sup_fqcn = self.resolve_type_fqcn(sup)?;
                        self.resolver.has_member_on_type(&sup_fqcn, member, false)?;
                    }
                }
                return Some(false);
            }
            return None;
        }

        if allow_instance_or_static {
            let inst = self.resolver.has_member_on_type(owner_fqcn, member, false);
            if inst == Some(true) {
                return Some(true);
            }
            let stat = self.resolver.has_member_on_type(owner_fqcn, member, true);
            if stat == Some(true) {
                return Some(true);
            }
            if inst == Some(false) && stat == Some(false) {
                return Some(false);
            }
            return None;
        }

        self.resolver
            .has_member_on_type(owner_fqcn, member, static_only)
    }

    fn is_known_enclosing_member(&self, ident: &str, scopes: &[ScopeFrame]) -> bool {
        if self.summary.all_declared_members.contains(ident) {
            return true;
        }
        if ident == "log" && self.has_lombok_log {
            return true;
        }
        for frame in scopes.iter().rev() {
            if let Some(ref cls) = frame.enclosing_class
                && let Some(supers) = self.summary.class_supers.get(cls)
            {
                for sup in supers {
                    if let Some(sup_fqcn) = self.resolve_type_fqcn(sup)
                        && self.resolver.has_member_on_type(&sup_fqcn, ident, false) == Some(true)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn enclosing_has_uninspectable_super(&self, scopes: &[ScopeFrame]) -> bool {
        for frame in scopes.iter().rev() {
            if let Some(ref cls) = frame.enclosing_class {
                if self.summary.has_uninspectable_super.contains(cls) {
                    return true;
                }
                if let Some(supers) = self.summary.class_supers.get(cls) {
                    for sup in supers {
                        let Some(sup_fqcn) = self.resolve_type_fqcn(sup) else {
                            return true;
                        };
                        if self
                            .resolver
                            .has_member_on_type(&sup_fqcn, "toString", false)
                            .is_none()
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    fn is_known_static_import(&self, ident: &str) -> bool {
        self.imports.iter().any(|imp| {
            imp.is_static
                && (imp.local_name() == Some(ident)
                    || (imp.is_wildcard && {
                        let owner = imp.path.trim_end_matches(".*");
                        self.resolver.has_member_on_type(owner, ident, true) == Some(true)
                    }))
        })
    }

    /// Zero-false-positive gate applied before flagging an unresolved root identifier or type.
    ///
    /// - Kotlin: lowercase names may be extension members, scope-function receivers or
    ///   same-package top-level declarations, so only type names are ever flagged.
    /// - Capitalized names may be same-package types from unopened files or members of
    ///   non-static wildcard imports, so they are flagged only when the host enumerated the
    ///   workspace types and no on-demand (`.*`) type import exists.
    fn may_flag_unresolved(&self, name: &str) -> bool {
        // Lombok generates `FooBuilder` types and accessors (`getX()`) invisible to this scan.
        if self.uses_lombok
            && (name.ends_with("Builder")
                || ["get", "set", "is", "with", "builder", "toBuilder"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix)))
        {
            return false;
        }
        if is_capitalized(name) {
            self.resolver.knows_workspace_types()
                && !self
                    .imports
                    .iter()
                    .any(|imp| !imp.is_static && imp.is_wildcard)
        } else {
            self.language != SourceLanguageKind::Kotlin
        }
    }

    fn has_static_wildcard_import(&self) -> bool {
        self.imports
            .iter()
            .any(|imp| imp.is_static && imp.is_wildcard)
    }

    fn push_diag(&mut self, tok: &Token, kind: DiagnosticHighlightKind, message: String) {
        if self.out.len() >= self.max_diagnostics {
            return;
        }
        self.out.push(EditorDiagnostic {
            range: tok.range.clone(),
            line: tok.line,
            col: tok.col,
            severity: DiagnosticSeverity::Error,
            kind,
            source: DiagnosticSource::LocalSemantic,
            code: None,
            message,
        });
    }
}

// ---------------------------------------------------------------------------
// Small AST/token helpers
// ---------------------------------------------------------------------------

fn skip_balanced_parens(tokens: &[Token], mut i: usize) -> usize {
    if !tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        return i;
    }
    let mut depth = 0usize;
    while i < tokens.len() {
        match tokens[i].kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    i
}

fn skip_balanced_angles(tokens: &[Token], mut i: usize) -> usize {
    if !tokens.get(i).is_some_and(|t| t.kind == TokKind::LAngle) {
        return i;
    }
    let mut depth = 0usize;
    while i < tokens.len() {
        match tokens[i].kind {
            TokKind::LAngle => depth += 1,
            TokKind::RAngle => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            TokKind::Semi | TokKind::LBrace | TokKind::RBrace => return i,
            _ => {}
        }
        i += 1;
    }
    i
}

enum ScopeVarLookup {
    NotFound,
    Found(Option<String>),
}

fn lookup_var_in_scopes(name: &str, scopes: &[ScopeFrame]) -> ScopeVarLookup {
    for frame in scopes.iter().rev() {
        if let Some(ty) = frame.vars.get(name) {
            return ScopeVarLookup::Found(ty.clone());
        }
    }
    ScopeVarLookup::NotFound
}

fn is_type_param_in_scopes(name: &str, scopes: &[ScopeFrame]) -> bool {
    scopes.iter().rev().any(|f| f.type_params.contains(name))
}

fn is_capitalized(word: &str) -> bool {
    word.chars().next().is_some_and(char::is_uppercase)
}

fn is_type_decl_keyword(word: &str, lang: SourceLanguageKind) -> bool {
    match lang {
        SourceLanguageKind::Java => matches!(word, "class" | "interface" | "enum" | "record"),
        SourceLanguageKind::Kotlin => {
            matches!(
                word,
                "class" | "interface" | "enum" | "object" | "typealias"
            )
        }
        _ => false,
    }
}

fn is_java_modifier(word: &str) -> bool {
    matches!(
        word,
        "public"
            | "protected"
            | "private"
            | "static"
            | "final"
            | "abstract"
            | "synchronized"
            | "native"
            | "strictfp"
            | "transient"
            | "volatile"
            | "default"
            | "sealed"
            | "non-sealed"
    )
}

fn is_decl_modifier_or_kw(word: &str, lang: SourceLanguageKind) -> bool {
    if lang == SourceLanguageKind::Java {
        return is_java_modifier(word);
    }
    matches!(
        word,
        "public"
            | "private"
            | "protected"
            | "internal"
            | "open"
            | "final"
            | "abstract"
            | "override"
            | "inline"
            | "noinline"
            | "crossinline"
            | "suspend"
            | "tailrec"
            | "operator"
            | "infix"
            | "external"
            | "actual"
            | "expect"
            | "data"
            | "sealed"
            | "inner"
            | "annotation"
            | "companion"
            | "const"
            | "lateinit"
            | "val"
            | "var"
            | "fun"
    )
}

fn is_control_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "return"
            | "throw"
            | "try"
            | "catch"
            | "finally"
            | "when"
            | "break"
            | "continue"
            | "new"
            | "yield"
    )
}

fn is_keyword_or_primitive(word: &str, lang: SourceLanguageKind) -> bool {
    match lang {
        SourceLanguageKind::Java => {
            JAVA_KEYWORDS.contains(&word) || matches!(word, "record" | "permits" | "when")
        }
        SourceLanguageKind::Kotlin => {
            KOTLIN_KEYWORDS.contains(&word) || is_kotlin_builtin_type(word) || word == "it"
        }
        _ => false,
    }
}

/// Types from Kotlin's default imports (`kotlin.*`, `kotlin.annotation.*`, `kotlin.jvm.*`, ...)
/// beyond the core built-ins.
const KOTLIN_DEFAULT_IMPORT_TYPES: &[&str] = &[
    "Suppress",
    "Deprecated",
    "DeprecationLevel",
    "ReplaceWith",
    "PublishedApi",
    "OptIn",
    "RequiresOptIn",
    "DslMarker",
    "BuilderInference",
    "JvmStatic",
    "JvmField",
    "JvmOverloads",
    "JvmName",
    "JvmInline",
    "JvmRecord",
    "JvmSuppressWildcards",
    "JvmWildcard",
    "JvmDefault",
    "Throws",
    "Volatile",
    "Synchronized",
    "Transient",
    "Strictfp",
    "Target",
    "Retention",
    "Repeatable",
    "MustBeDocumented",
    "AnnotationTarget",
    "AnnotationRetention",
    "Lazy",
    "LazyThreadSafetyMode",
    "Pair",
    "Triple",
    "Result",
    "KotlinVersion",
    "UInt",
    "ULong",
    "UShort",
    "UByte",
    "Sequence",
    "IntRange",
    "LongRange",
    "CharRange",
    "ClosedRange",
    "Regex",
    "MatchResult",
    "Comparator",
    "Function",
    "Annotation",
    "Enum",
    "Array",
    "IntArray",
    "LongArray",
    "ByteArray",
    "ShortArray",
    "CharArray",
    "FloatArray",
    "DoubleArray",
    "BooleanArray",
    "ArrayList",
    "HashMap",
    "HashSet",
    "LinkedHashMap",
    "LinkedHashSet",
    "Iterator",
    "MutableIterator",
    "ListIterator",
    "Grouping",
    "IndexedValue",
];

fn is_kotlin_builtin_type(word: &str) -> bool {
    KOTLIN_DEFAULT_IMPORT_TYPES.contains(&word)
        || matches!(
            word,
            "Any"
                | "Unit"
                | "Nothing"
                | "Boolean"
                | "Byte"
                | "Short"
                | "Int"
                | "Long"
                | "Float"
                | "Double"
                | "Char"
                | "String"
                | "CharSequence"
                | "Number"
                | "Throwable"
                | "Exception"
                | "Error"
                | "Comparable"
                | "Iterable"
                | "Collection"
                | "MutableCollection"
                | "List"
                | "MutableList"
                | "Set"
                | "MutableSet"
                | "Map"
                | "MutableMap"
                | "Pair"
                | "Triple"
                | "Array"
                | "IntArray"
                | "LongArray"
                | "BooleanArray"
                | "ByteArray"
                | "CharArray"
                | "FloatArray"
                | "DoubleArray"
                | "ShortArray"
                | "Sequence"
                | "Result"
                | "Lazy"
                | "Regex"
                | "MatchResult"
                | "Function"
        )
}

fn is_kotlin_builtin_symbol(word: &str) -> bool {
    matches!(
        word,
        "println"
            | "print"
            | "readln"
            | "readlnOrNull"
            | "listOf"
            | "mutableListOf"
            | "emptyList"
            | "setOf"
            | "mutableSetOf"
            | "emptySet"
            | "mapOf"
            | "mutableMapOf"
            | "emptyMap"
            | "arrayOf"
            | "intArrayOf"
            | "longArrayOf"
            | "sequenceOf"
            | "lazy"
            | "TODO"
            | "error"
            | "require"
            | "requireNotNull"
            | "check"
            | "checkNotNull"
            | "assert"
            | "repeat"
            | "run"
            | "let"
            | "also"
            | "apply"
            | "with"
            | "takeIf"
            | "takeUnless"
            | "to"
    )
}

fn looks_like_package_qualified_type(src: &str, tokens: &[Token], idx: usize) -> bool {
    let first = tokens[idx].text(src);
    if !matches!(
        first,
        "java" | "javax" | "org" | "com" | "net" | "io" | "dev" | "kotlin" | "kotlinx" | "jakarta"
    ) {
        return false;
    }
    let mut cur = idx;
    while cur + 2 < tokens.len()
        && tokens[cur + 1].kind == TokKind::Dot
        && tokens[cur + 2].kind == TokKind::Ident
    {
        if is_capitalized(tokens[cur + 2].text(src)) {
            return true;
        }
        cur += 2;
    }
    false
}

/// Collects every lambda parameter name in the file: `x ->`, `(a, b) ->` and typed
/// `(String a, int b) ->` forms (the last identifier before each `,` / `)`).
fn collect_lambda_param_names(src: &str, tokens: &[Token]) -> HashSet<String> {
    let mut names = HashSet::new();
    for (arrow, tok) in tokens.iter().enumerate() {
        if tok.kind != TokKind::Arrow || arrow == 0 {
            continue;
        }
        let prev = &tokens[arrow - 1];
        if prev.kind == TokKind::Ident {
            names.insert(prev.text(src).to_owned());
            continue;
        }
        if prev.kind != TokKind::RParen {
            continue;
        }
        let mut i = arrow - 1;
        let mut last_ident: Option<&str> = None;
        while i > 0 {
            i -= 1;
            match tokens[i].kind {
                TokKind::Ident => {
                    if last_ident.is_none() {
                        last_ident = Some(tokens[i].text(src));
                    }
                }
                TokKind::Comma | TokKind::LParen => {
                    if let Some(name) = last_ident.take() {
                        names.insert(name.to_owned());
                    }
                    if tokens[i].kind == TokKind::LParen {
                        break;
                    }
                }
                TokKind::Dot | TokKind::LAngle | TokKind::RAngle | TokKind::At => {}
                _ => break,
            }
        }
    }
    names
}

/// Returns `true` for `name` in `@Ann(name = ...)` / `@Ann(a = 1, name = ...)`.
fn is_annotation_named_arg(tokens: &[Token], idx: usize) -> bool {
    tokens.get(idx + 1).is_some_and(|t| t.kind == TokKind::Eq)
        && idx > 0
        && matches!(tokens[idx - 1].kind, TokKind::LParen | TokKind::Comma)
}

/// Collects every identifier that appears in a declaring position anywhere in the file:
///
/// - `Type name =`, `Type name;`, `Type name,`, `Type name)`, `Type name(`, `Type name:`,
///   `class Name {`, `record Name(` (preceded by a non-keyword identifier, `>`, `]` or a type
///   declaration keyword),
/// - generic type parameters `<T>`, `<K, V>`, `<S extends X>`,
/// - enum-constant-like `NAME(`, `NAME,`, `NAME;` following `{` or `,`,
/// - Kotlin `val` / `var` / `fun` / `object` names.
fn collect_declared_names(
    src: &str,
    tokens: &[Token],
    lang: SourceLanguageKind,
) -> HashSet<String> {
    let mut names = HashSet::new();
    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != TokKind::Ident {
            continue;
        }
        let name = tok.text(src);
        let prev = i.checked_sub(1).map(|p| &tokens[p]);
        let next = tokens.get(i + 1).map(|t| t.kind);
        let declaring_follower = matches!(
            next,
            Some(
                TokKind::Eq
                    | TokKind::Semi
                    | TokKind::Comma
                    | TokKind::RParen
                    | TokKind::LParen
                    | TokKind::Colon
                    | TokKind::LBrace
                    | TokKind::LAngle
                    | TokKind::LBracket
            )
        );
        let Some(prev) = prev else {
            continue;
        };
        match prev.kind {
            TokKind::Ident => {
                let p = prev.text(src);
                let keyword_prev = is_keyword_or_primitive(p, lang)
                    && !is_type_decl_keyword(p, lang)
                    && !matches!(
                        p,
                        "val"
                            | "var"
                            | "fun"
                            | "int"
                            | "long"
                            | "short"
                            | "byte"
                            | "char"
                            | "boolean"
                            | "double"
                            | "float"
                            | "void"
                            | "final"
                    );
                if declaring_follower && !keyword_prev {
                    names.insert(name.to_owned());
                }
            }
            TokKind::RAngle | TokKind::RBracket | TokKind::Question => {
                if declaring_follower {
                    names.insert(name.to_owned());
                }
            }
            TokKind::LAngle | TokKind::Comma
                if matches!(next, Some(TokKind::RAngle | TokKind::Comma))
                    && name.len() <= 2
                    && name.starts_with(|c: char| c.is_ascii_uppercase()) =>
            {
                names.insert(name.to_owned());
            }
            TokKind::LAngle | TokKind::Comma
                if tokens
                    .get(i + 1)
                    .is_some_and(|t| t.kind == TokKind::Ident && t.text(src) == "extends") =>
            {
                names.insert(name.to_owned());
            }
            TokKind::LBrace | TokKind::Comma | TokKind::RParen
                if matches!(
                    next,
                    Some(TokKind::LParen | TokKind::Comma | TokKind::Semi | TokKind::LBrace)
                ) && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') =>
            {
                names.insert(name.to_owned());
            }
            _ => {}
        }
    }
    names
}

fn is_inside_arrow_lambda_params(tokens: &[Token], idx: usize) -> bool {
    // Handles `(a, b) -> ...`
    let mut scan = idx;
    let mut depth = 0usize;
    while scan < tokens.len() && scan <= idx + 12 {
        match tokens[scan].kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => {
                if depth == 0 {
                    return tokens
                        .get(scan + 1)
                        .is_some_and(|t| t.kind == TokKind::Arrow);
                }
                depth -= 1;
            }
            TokKind::Semi | TokKind::LBrace | TokKind::RBrace => return false,
            _ => {}
        }
        scan += 1;
    }
    false
}

fn is_method_header_at(src: &str, tokens: &[Token], idx: usize, lang: SourceLanguageKind) -> bool {
    if lang == SourceLanguageKind::Kotlin {
        return tokens[idx].text(src) == "fun";
    }
    let Some(lparen) = find_method_lparen(tokens, idx) else {
        return false;
    };
    let after_parens = skip_balanced_parens(tokens, lparen);
    // Followed by `{`, `throws`, or `;` (interface/abstract method)
    matches!(
        tokens.get(after_parens).map(|t| t.kind),
        Some(TokKind::LBrace | TokKind::Semi)
    ) || tokens
        .get(after_parens)
        .is_some_and(|t| t.kind == TokKind::Ident && t.text(src) == "throws")
}

fn find_method_lparen(tokens: &[Token], mut idx: usize) -> Option<usize> {
    if tokens.get(idx)?.kind != TokKind::Ident {
        return None;
    }
    // Constructor `Name(...)`
    if tokens
        .get(idx + 1)
        .is_some_and(|t| t.kind == TokKind::LParen)
    {
        return Some(idx + 1);
    }
    // `RetType [<...>] [[]] name (`
    idx += 1;
    while tokens.get(idx).is_some_and(|t| t.kind == TokKind::Dot)
        && tokens
            .get(idx + 1)
            .is_some_and(|t| t.kind == TokKind::Ident)
    {
        idx += 2;
    }
    if tokens.get(idx).is_some_and(|t| t.kind == TokKind::LAngle) {
        idx = skip_balanced_angles(tokens, idx);
    }
    while tokens.get(idx).is_some_and(|t| t.kind == TokKind::LBracket)
        && tokens
            .get(idx + 1)
            .is_some_and(|t| t.kind == TokKind::RBracket)
    {
        idx += 2;
    }
    if tokens.get(idx)?.kind == TokKind::Ident
        && tokens
            .get(idx + 1)
            .is_some_and(|t| t.kind == TokKind::LParen)
    {
        return Some(idx + 1);
    }
    None
}

fn try_parse_java_local_var(
    src: &str,
    tokens: &[Token],
    idx: usize,
) -> Option<(String, Option<String>, usize)> {
    // Only recognize at statement start (after `;`, `{`, `}`, `(`, or `final`)
    let prev = tokens.get(idx.wrapping_sub(1)).map(|t| t.kind);
    if !matches!(
        prev,
        None | Some(TokKind::Semi | TokKind::LBrace | TokKind::RBrace | TokKind::LParen)
    ) && !tokens
        .get(idx.wrapping_sub(1))
        .is_some_and(|t| t.kind == TokKind::Ident && t.text(src) == "final")
    {
        return None;
    }
    let ty_tok = tokens.get(idx)?;
    if ty_tok.kind != TokKind::Ident {
        return None;
    }
    let ty_word = ty_tok.text(self_or_src(src));
    if matches!(
        ty_word,
        "return" | "throw" | "yield" | "case" | "new" | "import" | "package" | "final"
    ) {
        return None;
    }
    let mut k = idx + 1;
    while tokens.get(k).is_some_and(|t| t.kind == TokKind::Dot)
        && tokens.get(k + 1).is_some_and(|t| t.kind == TokKind::Ident)
    {
        k += 2;
    }
    if tokens.get(k).is_some_and(|t| t.kind == TokKind::LAngle) {
        k = skip_balanced_angles(tokens, k);
    }
    while tokens.get(k).is_some_and(|t| t.kind == TokKind::LBracket)
        && tokens
            .get(k + 1)
            .is_some_and(|t| t.kind == TokKind::RBracket)
    {
        k += 2;
    }
    let name_tok = tokens.get(k)?;
    if name_tok.kind != TokKind::Ident {
        return None;
    }
    let name = name_tok.text(src);
    if is_keyword_or_primitive(name, SourceLanguageKind::Java) {
        return None;
    }
    let after = tokens.get(k + 1).map(|t| t.kind);
    let is_for_each_colon = after == Some(TokKind::Colon);
    if matches!(after, Some(TokKind::Eq | TokKind::Semi | TokKind::Comma)) || is_for_each_colon {
        let var_ty = (ty_word != "var").then(|| ty_word.to_owned());
        return Some((name.to_owned(), var_ty, k));
    }
    None
}

const fn self_or_src(src: &str) -> &str {
    src
}

fn collect_paren_decl_params(
    src: &str,
    tokens: &[Token],
    lparen_idx: usize,
    lang: SourceLanguageKind,
    out: &mut Vec<(String, Option<String>)>,
) {
    let end = skip_balanced_parens(tokens, lparen_idx);
    let mut i = lparen_idx + 1;
    let end_inner = end.saturating_sub(1);

    if lang == SourceLanguageKind::Kotlin {
        while i < end_inner {
            if tokens[i].kind == TokKind::Ident
                && tokens.get(i + 1).is_some_and(|t| t.kind == TokKind::Colon)
            {
                let name = tokens[i].text(src);
                if !is_keyword_or_primitive(name, lang) {
                    let ty = tokens
                        .get(i + 2)
                        .filter(|t| t.kind == TokKind::Ident)
                        .map(|t| t.text(src).to_owned());
                    out.push((name.to_owned(), ty));
                }
            } else if tokens[i].kind == TokKind::Ident
                && matches!(tokens[i].text(src), "in")
                && let Some(prev) = tokens.get(i.wrapping_sub(1))
                && prev.kind == TokKind::Ident
            {
                out.push((prev.text(src).to_owned(), None));
            }
            i += 1;
        }
        return;
    }

    // Java parameters & enhanced-for `(Type name : col)` / `catch (ExA | ExB e)`
    let mut last_type: Option<String> = None;
    while i < end_inner {
        match tokens[i].kind {
            TokKind::LAngle => {
                i = skip_balanced_angles(tokens, i);
                continue;
            }
            TokKind::At => {
                i += 1;
                if tokens.get(i).is_some_and(|t| t.kind == TokKind::Ident) {
                    i += 1;
                }
                if tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
                    i = skip_balanced_parens(tokens, i);
                }
                continue;
            }
            TokKind::Eq => {
                // In `for (int i = 0; i < n; i++)`, variable before `=` was already captured.
                while i < end_inner && tokens[i].kind != TokKind::Semi {
                    i += 1;
                }
                continue;
            }
            TokKind::Ident => {
                let w = tokens[i].text(src);
                if matches!(w, "final" | "var") {
                    if w == "var" {
                        last_type = None;
                    }
                    i += 1;
                    continue;
                }
                let next_kind = tokens.get(i + 1).map(|t| t.kind);
                let is_param_name = matches!(
                    next_kind,
                    Some(
                        TokKind::Comma
                            | TokKind::RParen
                            | TokKind::Colon
                            | TokKind::Eq
                            | TokKind::Semi
                    )
                ) && i < end_inner;
                if is_param_name && !is_keyword_or_primitive(w, lang) {
                    out.push((w.to_owned(), last_type.take()));
                } else if !is_keyword_or_primitive(w, lang) {
                    last_type = Some(w.to_owned());
                }
            }
            TokKind::Comma | TokKind::Semi => {
                last_type = None;
            }
            _ => {}
        }
        i += 1;
    }
}

fn collect_kotlin_lambda_params(
    src: &str,
    tokens: &[Token],
    mut i: usize,
    lang: SourceLanguageKind,
    vars: &mut HashMap<String, Option<String>>,
) {
    if lang != SourceLanguageKind::Kotlin {
        return;
    }
    let mut candidates = Vec::new();
    let limit = (i + 16).min(tokens.len());
    while i < limit {
        match tokens[i].kind {
            TokKind::Arrow => {
                for name in candidates {
                    vars.insert(name, None);
                }
                return;
            }
            TokKind::Ident => {
                let w = tokens[i].text(src);
                if !is_keyword_or_primitive(w, lang) {
                    candidates.push(w.to_owned());
                }
            }
            TokKind::Comma | TokKind::Colon => {}
            _ => return,
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestResolver {
        known_types: HashSet<String>,
        known_members: HashMap<String, HashSet<String>>,
    }

    impl TestResolver {
        fn new() -> Self {
            Self {
                known_types: HashSet::new(),
                known_members: HashMap::new(),
            }
        }
    }

    impl SymbolTypeResolver for TestResolver {
        fn has_type(&self, fqcn: &str) -> bool {
            self.known_types.contains(fqcn) || has_builtin_jdk_type(fqcn)
        }

        fn has_member_on_type(
            &self,
            owner_fqcn: &str,
            member_name: &str,
            static_only: bool,
        ) -> Option<bool> {
            if let Some(members) = self.known_members.get(owner_fqcn) {
                return Some(members.contains(member_name));
            }
            has_builtin_jdk_member(owner_fqcn, member_name, static_only)
        }

        fn has_workspace_type(&self, _package_name: Option<&str>, _simple_name: &str) -> bool {
            false
        }

        fn knows_workspace_types(&self) -> bool {
            true
        }
    }

    #[test]
    fn java_detects_unresolved_identifier_and_allows_valid_jdk_calls() {
        let src = "\
package dev.kova.demo;
import java.util.Objects;

public class Demo {
    public static void main(String[] args) {
        String ok = Objects.requireNonNull(\"hi\");
        String bad = nonNull;
    }
}
";
        let ctx = LocalAnalysisContext {
            language: SourceLanguageKind::Java,
            ..LocalAnalysisContext::default()
        };
        let diags = analyze_local_diagnostics(src, &ctx, &NoopSymbolTypeResolver);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].kind, DiagnosticHighlightKind::UnresolvedSymbol);
        assert_eq!(diags[0].source, DiagnosticSource::LocalSemantic);
        assert_eq!(&src[diags[0].range.clone()], "nonNull");
        assert!(diags[0].message.contains("nonNull"));
    }

    #[test]
    fn java_detects_unresolved_type_and_member_when_resolver_inspects_type() {
        let mut resolver = TestResolver::new();
        resolver.known_types.insert("java.util.Objects".to_owned());
        resolver.known_members.insert(
            "java.util.Objects".to_owned(),
            HashSet::from(["requireNonNull".to_owned(), "compare".to_owned()]),
        );

        let src = "\
import java.util.Objects;
class A {
    void f(String s) {
        Objects.requireNonNull(s);
        Objects.missingMethod();
        MissingType t = null;
    }
}
";
        let ctx = LocalAnalysisContext {
            language: SourceLanguageKind::Java,
            ..LocalAnalysisContext::default()
        };
        let diags = analyze_local_diagnostics(src, &ctx, &resolver);
        assert!(
            diags
                .iter()
                .any(|d| &src[d.range.clone()] == "missingMethod"
                    && d.kind == DiagnosticHighlightKind::Both)
        );
        assert!(diags.iter().any(|d| &src[d.range.clone()] == "MissingType"
            && d.kind == DiagnosticHighlightKind::UnresolvedSymbol));
        assert!(
            !diags
                .iter()
                .any(|d| &src[d.range.clone()] == "requireNonNull")
        );
    }

    #[test]
    fn valid_java_with_lambdas_loops_comments_and_strings_has_zero_false_positives() {
        let src = "\
package dev.kova.demo;
import java.util.List;

public final class KovaApplication {
    private static final String ENGINE = \"nonNull inside string\";
    // nonNull inside comment
    public static void main(String[] args) {
        var features = List.of(\"a\", \"b\");
        for (String item : features) {
            System.out.println(item);
        }
        features.forEach(x -> System.out.println(x));
    }
}
";
        let ctx = LocalAnalysisContext {
            language: SourceLanguageKind::Java,
            ..LocalAnalysisContext::default()
        };
        let diags = analyze_local_diagnostics(src, &ctx, &NoopSymbolTypeResolver);
        assert_eq!(diags, Vec::new());
    }

    #[test]
    fn kotlin_flags_unresolved_types_but_never_lowercase_receiver_members() {
        let src = "\
package dev.kova.demo

class Greeter(val prefix: String) {
    fun greet(target: String): String {
        val msg = listOf(prefix, target)
        println(msg)
        val other: MissingType? = null
        project.parentFile.writeText(\"x\")
        return missingIdent
    }
}
";
        let ctx = LocalAnalysisContext {
            language: SourceLanguageKind::Kotlin,
            ..LocalAnalysisContext::default()
        };
        let diags = analyze_local_diagnostics(src, &ctx, &TestResolver::new());
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(&src[diags[0].range.clone()], "MissingType");
    }

    #[test]
    fn enums_annotations_and_lombok_have_zero_false_positives() {
        let src = "\
package dev.kova.demo;
import java.util.Arrays;
import lombok.Getter;
import lombok.extern.slf4j.Slf4j;

@Slf4j
@Getter
public enum Color {
    RED, GREEN;
    private final String label = \"x\";

    public static boolean exists(String value) {
        log.info(\"checking {}\", value);
        return Arrays.stream(values()).map(Color::name).anyMatch(n -> n.equals(value));
    }

    public String describe() {
        return RED.getLabel() + Color.valueOf(\"RED\").ordinal() + this.toString();
    }
}

@interface Marker {
    String value() default \"\";
}
";
        let ctx = LocalAnalysisContext {
            language: SourceLanguageKind::Java,
            ..LocalAnalysisContext::default()
        };
        let diags = analyze_local_diagnostics(src, &ctx, &TestResolver::new());
        assert_eq!(diags, Vec::new());
    }

    #[test]
    fn unknown_types_are_not_flagged_without_workspace_index_or_with_wildcard_imports() {
        let src = "\
package dev.kova.demo;
class A {
    void f() {
        SamePackageType t = SamePackageType.create();
    }
}
";
        let ctx = LocalAnalysisContext {
            language: SourceLanguageKind::Java,
            ..LocalAnalysisContext::default()
        };
        assert_eq!(
            analyze_local_diagnostics(src, &ctx, &NoopSymbolTypeResolver),
            Vec::new()
        );
        let wildcard = src.replace("class A", "import org.example.*;\nclass A");
        assert_eq!(
            analyze_local_diagnostics(&wildcard, &ctx, &TestResolver::new()),
            Vec::new()
        );
        let flagged = analyze_local_diagnostics(src, &ctx, &TestResolver::new());
        assert!(
            flagged
                .iter()
                .any(|d| &src[d.range.clone()] == "SamePackageType")
        );
    }

    #[test]
    fn merge_respects_precedence_and_deduplicates_lsp_and_build() {
        let syntax = vec![EditorDiagnostic {
            range: 40..41,
            line: 4,
            col: 10,
            severity: DiagnosticSeverity::Error,
            kind: DiagnosticHighlightKind::SyntaxOrType,
            source: DiagnosticSource::LocalSyntax,
            code: None,
            message: "Syntax error: missing `;`".to_owned(),
        }];
        let semantic_overlapping = EditorDiagnostic {
            range: 10..17,
            line: 2,
            col: 5,
            severity: DiagnosticSeverity::Error,
            kind: DiagnosticHighlightKind::UnresolvedSymbol,
            source: DiagnosticSource::LocalSemantic,
            code: None,
            message: "Cannot resolve symbol 'nonNull'".to_owned(),
        };
        let semantic_extra = EditorDiagnostic {
            range: 25..30,
            line: 3,
            col: 5,
            severity: DiagnosticSeverity::Error,
            kind: DiagnosticHighlightKind::UnresolvedSymbol,
            source: DiagnosticSource::LocalSemantic,
            code: None,
            message: "Cannot resolve symbol 'other'".to_owned(),
        };
        let lsp = vec![EditorDiagnostic {
            range: 10..17,
            line: 2,
            col: 5,
            severity: DiagnosticSeverity::Error,
            kind: DiagnosticHighlightKind::Both,
            source: DiagnosticSource::Lsp,
            code: Some("33554515".to_owned()),
            message: "nonNull cannot be resolved to a variable".to_owned(),
        }];
        let build = vec![EditorDiagnostic {
            range: 10..17,
            line: 2,
            col: 5,
            severity: DiagnosticSeverity::Error,
            kind: DiagnosticHighlightKind::SyntaxOrType,
            source: DiagnosticSource::Build,
            code: None,
            message: "nonNull cannot be resolved to a variable".to_owned(),
        }];

        // Overlapping LocalSemantic is suppressed, non-overlapping LocalSemantic is kept,
        // identical Build+Lsp is deduplicated, and LocalSyntax is preserved.
        let merged = merge_document_diagnostics(
            &syntax,
            &[semantic_overlapping.clone(), semantic_extra.clone()],
            &lsp,
            false,
            &build,
        );
        assert_eq!(merged.len(), 3);
        assert!(merged.iter().any(|d| d.source == DiagnosticSource::Lsp));
        assert!(!merged.iter().any(|d| d.source == DiagnosticSource::Build));
        assert!(
            merged
                .iter()
                .any(|d| d.source == DiagnosticSource::LocalSemantic && d.line == 3)
        );
        assert!(
            merged
                .iter()
                .any(|d| d.source == DiagnosticSource::LocalSyntax)
        );

        // When jdt.ls reports clean on the exact current revision, all LocalSemantic are suppressed,
        // while LocalSyntax stays visible until fixed.
        let clean_lsp = merge_document_diagnostics(
            &syntax,
            &[semantic_overlapping, semantic_extra],
            &[],
            true,
            &[],
        );
        assert_eq!(clean_lsp, syntax);
    }
}
