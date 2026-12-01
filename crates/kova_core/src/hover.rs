//! Headless Quick Documentation domain model, Javadoc/KDoc parser, signature tokenizer,
//! and fast Level-1 workspace resolver (`KOVA-075`).
//!
//! Lives in `kova_core` with zero GPUI, `tokio`, or `kova_syntax` dependencies.

use std::ops::Range;
use std::path::{Path, PathBuf};

use kova_buffer::BufferSnapshot;

use crate::navigation::resolver::{
    byte_to_line_col, count_braces, find_exact_ident_at_start, find_java_method_or_ctor_in_line,
    find_keyword_decl_in_line, is_ident_char, is_ident_start, match_java_type_and_name,
    match_local_var_decl_in_line, match_param_decl_in_line, parse_package_and_imports,
};
use crate::navigation::{
    SourceLanguageKind, SymbolQuery, extract_symbol_query, resolve_local_definition,
};

/// How a Quick Documentation request was triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoverDocTrigger {
    /// Mouse pointer lingered over an identifier (`~300 ms`).
    MouseHover,
    /// User pressed Quick Documentation shortcut (`F1` / `Ctrl+Q`).
    Shortcut,
}

/// Semantic kind of the documented symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HoverSymbolKind {
    /// Class or struct.
    Class,
    /// Interface or trait.
    Interface,
    /// Enum type.
    Enum,
    /// Java record.
    Record,
    /// Annotation type (`@interface` / `annotation class`).
    Annotation,
    /// Kotlin `object` / companion singleton or Rust module.
    Object,
    /// Method or function.
    Method,
    /// Constructor.
    Constructor,
    /// Field or property.
    Field,
    /// Enum constant.
    EnumConstant,
    /// Local variable.
    LocalVar,
    /// Function/method parameter.
    Parameter,
    /// Package or module namespace.
    Package,
    /// Fallback when the symbol kind is unspecified (e.g. raw LSP Markdown).
    #[default]
    Unknown,
}

/// Syntax token category used for lightweight highlighting of declaration signatures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoverSignatureTokenKind {
    /// Language keyword (`public`, `interface`, `final`, `fn`, `throws`).
    Keyword,
    /// Type name (`CollectedPaymentRepository`, `String`, `List`).
    Type,
    /// Built-in primitive or special type (`void`, `int`, `boolean`, `Unit`).
    TypeBuiltin,
    /// Method/function identifier.
    Function,
    /// Field or variable name.
    Property,
    /// Parameter name.
    Parameter,
    /// Annotation (`@Override`, `@Nullable`).
    Annotation,
    /// Delimiter or operator (`<`, `>`, `(`, `)`, `,`, `:`).
    Punctuation,
    /// String or char literal.
    String,
    /// Numeric literal.
    Number,
}

/// Highlight span inside [`HoverQuickDoc::signature`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverSignatureSpan {
    /// UTF-8 byte range inside `HoverQuickDoc::signature`.
    pub range: Range<usize>,
    /// Token category mapped to `KovaTheme::tokens().syntax` by the UI.
    pub kind: HoverSignatureTokenKind,
}

/// Parsed Javadoc / `KDoc` / Rustdoc sections for a symbol.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HoverJavadoc {
    /// Main prose summary / description.
    pub summary: String,
    /// `@param` entries `(name, description)`.
    pub params: Vec<(String, String)>,
    /// `@return` description, if present.
    pub returns: Option<String>,
    /// `@throws` / `@exception` entries `(exception_type, description)`.
    pub throws: Vec<(String, String)>,
    /// `@deprecated` notice, if present.
    pub deprecated: Option<String>,
    /// Optional raw Markdown fallback (e.g. from `jdt.ls` when sections were not split).
    pub raw_markdown: Option<String>,
}

impl HoverJavadoc {
    /// Returns `true` when every structured and raw field is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.summary.trim().is_empty()
            && self.params.is_empty()
            && self.returns.as_ref().is_none_or(|s| s.trim().is_empty())
            && self.throws.is_empty()
            && self.deprecated.as_ref().is_none_or(|s| s.trim().is_empty())
            && self
                .raw_markdown
                .as_ref()
                .is_none_or(|s| s.trim().is_empty())
    }
}

/// Where the documented symbol comes from (displayed in the card footer).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HoverDocOrigin {
    /// Symbol defined inside a workspace module (`kitchen-management-api`).
    WorkspaceModule {
        /// Human-readable module name.
        name: String,
        /// Workspace-relative file path.
        rel_path: PathBuf,
    },
    /// Symbol loaded from an external dependency `.jar` archive.
    JarArchive {
        /// Archive filename (e.g. `spring-data-commons-3.2.0.jar`).
        jar_name: String,
    },
    /// Symbol loaded from a JDK `.jmod` module (e.g. `java.base`).
    JdkModule {
        /// Module name (e.g. `java.base`).
        module_name: String,
    },
    /// Standalone compiled `.class` file on disk.
    BytecodeClass {
        /// Display label for the class origin.
        label: String,
    },
}

impl HoverDocOrigin {
    /// Short footer display label (`kitchen-management-api`, `java.base`, `spring-data-commons.jar`).
    #[must_use]
    pub fn display_label(&self) -> &str {
        match self {
            Self::WorkspaceModule { name, .. } => name,
            Self::JarArchive { jar_name } => jar_name,
            Self::JdkModule { module_name } => module_name,
            Self::BytecodeClass { label } => label,
        }
    }
}

/// Navigation target used when clicking the header breadcrumb or *Jump to Source*.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HoverJumpTarget {
    /// Source file inside the active workspace.
    WorkspaceFile {
        /// Project-relative path.
        rel_path: PathBuf,
        /// 1-based line number.
        line: usize,
        /// 1-based column number.
        column: usize,
    },
    /// External file on disk (e.g. decompiled cache or `src.zip` extract).
    ExternalFile {
        /// Absolute file path.
        path: PathBuf,
        /// 1-based line number.
        line: usize,
        /// 1-based column number.
        column: usize,
    },
    /// External JVM FQCN (e.g. `java.util.List`) for on-demand decompile navigation.
    ExternalFqcn {
        /// Canonical FQCN.
        fqcn: String,
        /// Optional member name on the type.
        member_name: Option<String>,
    },
}

/// Complete Quick Documentation payload rendered by the floating GPUI card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverQuickDoc {
    /// Short name of the documented symbol.
    pub symbol_name: String,
    /// Symbol classification.
    pub kind: HoverSymbolKind,
    /// Header breadcrumb: package name for types, declaring type FQCN for members, or `None` for locals.
    pub package_or_container: Option<String>,
    /// Canonical fully qualified name for *Copy FQN* when known.
    pub fqcn: Option<String>,
    /// Full readable declaration signature.
    pub signature: String,
    /// Highlight spans within [`Self::signature`].
    pub signature_tokens: Vec<HoverSignatureSpan>,
    /// Cleaned Javadoc / `KDoc` / Markdown content, if any.
    pub javadoc: Option<HoverJavadoc>,
    /// Origin module / JAR / JDK module shown in the footer.
    pub origin: Option<HoverDocOrigin>,
    /// Target for *Jump to Source* / breadcrumb click.
    pub source_target: Option<HoverJumpTarget>,
}

/// Output of Level-1 local hover resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalHoverDocResult {
    /// Resolved documentation card payload.
    pub doc: HoverQuickDoc,
    /// UTF-8 byte range of the hovered identifier in the active document.
    pub ident_range: Range<usize>,
}

const JAVA_SIG_KEYWORDS: &[&str] = &[
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "sealed",
    "non-sealed",
    "default",
    "synchronized",
    "native",
    "transient",
    "volatile",
    "strictfp",
    "class",
    "interface",
    "enum",
    "record",
    "extends",
    "implements",
    "throws",
    "permits",
    "fun",
    "val",
    "var",
    "object",
    "data",
    "open",
    "override",
    "suspend",
    "inline",
    "internal",
    "companion",
    "typealias",
    "operator",
    "infix",
    "tailrec",
    "pub",
    "fn",
    "struct",
    "trait",
    "type",
    "mod",
    "let",
    "mut",
    "const",
    "async",
    "unsafe",
    "where",
    "impl",
    "crate",
    "super",
    "in",
    "out",
    "new",
];

const BUILTIN_SIG_TYPES: &[&str] = &[
    "void", "boolean", "byte", "char", "short", "int", "long", "float", "double", "Unit",
    "Nothing", "Any", "Boolean", "Byte", "Short", "Int", "Long", "Float", "Double", "Char", "bool",
    "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32",
    "f64", "str", "Self",
];

/// Tokenizes a declaration signature into disjoint, sorted [`HoverSignatureSpan`] entries.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "single-pass character scanner for signature token highlighting"
)]
pub fn tokenize_signature(signature: &str) -> Vec<HoverSignatureSpan> {
    let mut spans = Vec::new();
    let bytes = signature.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut paren_depth = 0usize;
    let mut angle_depth = 0usize;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // String or char literals.
        if b == b'"' || b == b'\'' {
            let quote = b;
            let start = i;
            i += 1;
            let mut escape = false;
            while i < len {
                let cur = bytes[i];
                i += 1;
                if escape {
                    escape = false;
                } else if cur == b'\\' {
                    escape = true;
                } else if cur == quote {
                    break;
                }
            }
            spans.push(HoverSignatureSpan {
                range: start..i,
                kind: HoverSignatureTokenKind::String,
            });
            continue;
        }

        // Annotations (`@Override`, `@Nullable`, `@interface`).
        if b == b'@' {
            let start = i;
            i += 1;
            while i < len && (is_ident_char(char::from(bytes[i])) || bytes[i] == b'.') {
                i += 1;
            }
            let word = &signature[start..i];
            let kind = if word == "@interface" {
                HoverSignatureTokenKind::Keyword
            } else {
                HoverSignatureTokenKind::Annotation
            };
            spans.push(HoverSignatureSpan {
                range: start..i,
                kind,
            });
            continue;
        }

        // Multi-char operators (`->`, `::`, `...`).
        if signature[i..].starts_with("->") || signature[i..].starts_with("::") {
            spans.push(HoverSignatureSpan {
                range: i..i + 2,
                kind: HoverSignatureTokenKind::Punctuation,
            });
            i += 2;
            continue;
        }
        if signature[i..].starts_with("...") {
            spans.push(HoverSignatureSpan {
                range: i..i + 3,
                kind: HoverSignatureTokenKind::Punctuation,
            });
            i += 3;
            continue;
        }

        // Numeric literals.
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            spans.push(HoverSignatureSpan {
                range: start..i,
                kind: HoverSignatureTokenKind::Number,
            });
            continue;
        }

        // Identifiers / keywords.
        if is_ident_start(char::from(b)) {
            let start = i;
            i += 1;
            while i < len && is_ident_char(char::from(bytes[i])) {
                i += 1;
            }
            let word = &signature[start..i];
            let rest_trimmed = signature[i..].trim_start();
            let before_trimmed = signature[..start].trim_end();

            let kind = if word == "non" && signature[i..].starts_with("-sealed") {
                i += "-sealed".len();
                HoverSignatureTokenKind::Keyword
            } else if JAVA_SIG_KEYWORDS.contains(&word) {
                HoverSignatureTokenKind::Keyword
            } else if BUILTIN_SIG_TYPES.contains(&word) {
                HoverSignatureTokenKind::TypeBuiltin
            } else if rest_trimmed.starts_with('(') && angle_depth == 0 {
                HoverSignatureTokenKind::Function
            } else if paren_depth > 0
                && angle_depth == 0
                && (rest_trimmed.starts_with(',')
                    || rest_trimmed.starts_with(')')
                    || rest_trimmed.starts_with(':'))
            {
                if word.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                    && !rest_trimmed.starts_with(':')
                {
                    HoverSignatureTokenKind::Type
                } else {
                    HoverSignatureTokenKind::Parameter
                }
            } else if word.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                HoverSignatureTokenKind::Type
            } else if rest_trimmed.starts_with('.') {
                // Package segment like `java.util.List` -> keep neutral or punctuation; skip coloring as keyword.
                continue;
            } else if before_trimmed.ends_with("class")
                || before_trimmed.ends_with("interface")
                || before_trimmed.ends_with("enum")
                || before_trimmed.ends_with("record")
                || before_trimmed.ends_with("object")
                || before_trimmed.ends_with("struct")
                || before_trimmed.ends_with("trait")
            {
                HoverSignatureTokenKind::Type
            } else if rest_trimmed.is_empty()
                || rest_trimmed.starts_with('=')
                || rest_trimmed.starts_with(';')
                || rest_trimmed.starts_with(':')
            {
                HoverSignatureTokenKind::Property
            } else {
                continue;
            };

            spans.push(HoverSignatureSpan {
                range: start..i,
                kind,
            });
            continue;
        }

        // Single-byte punctuation / delimiters.
        match b {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'<' => angle_depth += 1,
            b'>' => angle_depth = angle_depth.saturating_sub(1),
            _ => {}
        }
        if b.is_ascii_punctuation() {
            let start = i;
            i += 1;
            spans.push(HoverSignatureSpan {
                range: start..i,
                kind: HoverSignatureTokenKind::Punctuation,
            });
            continue;
        }

        // Non-ASCII character inside an identifier/literal: advance to next UTF-8 char boundary.
        let ch_len = signature[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    spans
}

/// Parses a `/** ... */` Javadoc/KDoc block or `///` Rustdoc block directly preceding
/// 0-based line `decl_line_idx` in `lines`, skipping blank lines and annotations.
#[must_use]
pub fn parse_doc_comment(lines: &[&str], decl_line_idx: usize) -> Option<HoverJavadoc> {
    if decl_line_idx == 0 || lines.is_empty() {
        return None;
    }
    let mut idx = decl_line_idx.min(lines.len());
    let mut paren_balance: isize = 0;

    while idx > 0 {
        idx -= 1;
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() {
            continue;
        }
        if paren_balance > 0 {
            let opens =
                isize::try_from(trimmed.bytes().filter(|&b| b == b'(').count()).unwrap_or(0);
            let closes =
                isize::try_from(trimmed.bytes().filter(|&b| b == b')').count()).unwrap_or(0);
            paren_balance = (paren_balance + closes - opens).max(0);
            if trimmed.starts_with('@') || trimmed.starts_with("#[") {
                paren_balance = 0;
            }
            continue;
        }
        if trimmed.starts_with('@') || trimmed.starts_with("#[") {
            let opens =
                isize::try_from(trimmed.bytes().filter(|&b| b == b'(').count()).unwrap_or(0);
            let closes =
                isize::try_from(trimmed.bytes().filter(|&b| b == b')').count()).unwrap_or(0);
            if closes > opens {
                paren_balance = closes - opens;
            }
            continue;
        }

        // Rust `///` doc comments.
        if trimmed.starts_with("///") {
            let mut doc_lines = Vec::new();
            let mut cur = idx;
            loop {
                let t = lines[cur].trim();
                let Some(stripped) = t.strip_prefix("///") else {
                    break;
                };
                doc_lines.push(stripped.strip_prefix(' ').unwrap_or(stripped));
                if cur == 0 {
                    break;
                }
                cur -= 1;
            }
            doc_lines.reverse();
            return parse_cleaned_doc_lines(&doc_lines);
        }

        // Javadoc / KDoc `/** ... */` block.
        if trimmed.ends_with("*/") {
            let mut block_lines = Vec::new();
            let mut cur = idx;
            let mut found_start = false;
            loop {
                let raw = lines[cur].trim();
                if raw.starts_with("/**") {
                    found_start = true;
                    block_lines.push(raw);
                    break;
                }
                if raw.starts_with("/*") && !raw.starts_with("/**") {
                    // Regular `/* ... */` implementation comment, not Javadoc.
                    return None;
                }
                block_lines.push(raw);
                if cur == 0 {
                    break;
                }
                cur -= 1;
            }
            if !found_start {
                return None;
            }
            block_lines.reverse();
            return parse_javadoc_block(&block_lines);
        }

        // Regular single-line `//` comment above declaration is not Javadoc; stop scanning.
        return None;
    }

    None
}

fn parse_javadoc_block(raw_lines: &[&str]) -> Option<HoverJavadoc> {
    let mut cleaned: Vec<String> = Vec::with_capacity(raw_lines.len());
    for (idx, line) in raw_lines.iter().enumerate() {
        let mut s = line.trim();
        if idx == 0 {
            s = s.strip_prefix("/**").unwrap_or(s);
        }
        if idx + 1 == raw_lines.len() {
            s = s.strip_suffix("*/").unwrap_or(s);
        }
        s = s.trim_start();
        if let Some(after_star) = s.strip_prefix('*') {
            s = after_star.strip_prefix(' ').unwrap_or(after_star);
        }
        cleaned.push(s.trim_end().to_owned());
    }
    let refs: Vec<&str> = cleaned.iter().map(String::as_str).collect();
    parse_cleaned_doc_lines(&refs)
}

#[derive(Debug, Clone)]
enum ActiveTag {
    Summary,
    Param(String),
    Return,
    Throws(String),
    Deprecated,
    Ignored,
}

#[allow(
    clippy::too_many_lines,
    reason = "sequential Javadoc block tag state machine"
)]
fn parse_cleaned_doc_lines(lines: &[&str]) -> Option<HoverJavadoc> {
    let mut summary_lines: Vec<String> = Vec::new();
    let mut params: Vec<(String, String)> = Vec::new();
    let mut returns: Option<String> = None;
    let mut throws: Vec<(String, String)> = Vec::new();
    let mut deprecated: Option<String> = None;
    let mut active = ActiveTag::Summary;

    for raw in lines {
        let cleaned = clean_inline_javadoc(raw);
        let trimmed = cleaned.trim();

        if let Some(rest) = trimmed.strip_prefix('@') {
            if let Some(body) = rest
                .strip_prefix("param")
                .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
            {
                let body = body.trim();
                let (name, desc) = split_first_word(body);
                if name.is_empty() {
                    active = ActiveTag::Ignored;
                } else {
                    params.push((name.to_owned(), desc.to_owned()));
                    active = ActiveTag::Param(name.to_owned());
                }
                continue;
            }
            if let Some(body) = rest
                .strip_prefix("returns")
                .or_else(|| rest.strip_prefix("return"))
                .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
            {
                returns = Some(body.trim().to_owned());
                active = ActiveTag::Return;
                continue;
            }
            if let Some(body) = rest
                .strip_prefix("throws")
                .or_else(|| rest.strip_prefix("exception"))
                .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
            {
                let body = body.trim();
                let (exc, desc) = split_first_word(body);
                if exc.is_empty() {
                    active = ActiveTag::Ignored;
                } else {
                    throws.push((exc.to_owned(), desc.to_owned()));
                    active = ActiveTag::Throws(exc.to_owned());
                }
                continue;
            }
            if let Some(body) = rest
                .strip_prefix("deprecated")
                .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
            {
                let text = body.trim();
                deprecated = Some(if text.is_empty() {
                    "Deprecated".to_owned()
                } else {
                    text.to_owned()
                });
                active = ActiveTag::Deprecated;
                continue;
            }
            // Other block tags (`@see`, `@since`, `@author`, `@implNote`) do not pollute summary.
            active = ActiveTag::Ignored;
            continue;
        }

        match &active {
            ActiveTag::Summary => summary_lines.push(trimmed.to_owned()),
            ActiveTag::Param(name) => {
                if !trimmed.is_empty()
                    && let Some((_, desc)) = params.iter_mut().rev().find(|(n, _)| n == name)
                {
                    append_continuation(desc, trimmed);
                }
            }
            ActiveTag::Return => {
                if !trimmed.is_empty() {
                    let target = returns.get_or_insert_with(String::new);
                    append_continuation(target, trimmed);
                }
            }
            ActiveTag::Throws(exc) => {
                if !trimmed.is_empty()
                    && let Some((_, desc)) = throws.iter_mut().rev().find(|(e, _)| e == exc)
                {
                    append_continuation(desc, trimmed);
                }
            }
            ActiveTag::Deprecated => {
                if !trimmed.is_empty() {
                    let target = deprecated.get_or_insert_with(String::new);
                    append_continuation(target, trimmed);
                }
            }
            ActiveTag::Ignored => {}
        }
    }

    let summary = normalize_paragraphs(&summary_lines);
    let doc = HoverJavadoc {
        summary,
        params,
        returns: returns.filter(|s| !s.trim().is_empty()),
        throws,
        deprecated: deprecated.filter(|s| !s.trim().is_empty()),
        raw_markdown: None,
    };
    (!doc.is_empty()).then_some(doc)
}

fn split_first_word(s: &str) -> (&str, &str) {
    let trimmed = s.trim_start();
    match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim_start()),
        None => (trimmed, ""),
    }
}

fn append_continuation(target: &mut String, extra: &str) {
    if !target.is_empty() {
        target.push(' ');
    }
    target.push_str(extra);
}

fn normalize_paragraphs(lines: &[String]) -> String {
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current = String::new();
    for line in lines {
        let t = line.trim();
        if t.is_empty() {
            if !current.is_empty() {
                paragraphs.push(std::mem::take(&mut current));
            }
        } else if t.starts_with("- ") {
            if !current.is_empty() {
                paragraphs.push(std::mem::take(&mut current));
            }
            paragraphs.push(t.to_owned());
        } else {
            append_continuation(&mut current, t);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }
    paragraphs.join("\n\n")
}

/// Converts Javadoc inline tags (`{@code ...}`, `{@link ...}`) and common HTML markup into clean text.
#[must_use]
pub fn clean_inline_javadoc(input: &str) -> String {
    let after_tags = replace_javadoc_inline_tags(input);
    let after_html = strip_basic_html(&after_tags);
    decode_html_entities(&after_html)
}

fn replace_javadoc_inline_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find("{@") {
        out.push_str(&rest[..open]);
        let tag_start = &rest[open + 2..];
        let Some(close) = find_matching_brace(tag_start) else {
            out.push_str(&rest[open..]);
            return out;
        };
        let inner = &tag_start[..close];
        let (tag_name, body) = split_first_word(inner);
        match tag_name {
            "code" => {
                out.push('`');
                out.push_str(body.trim());
                out.push('`');
            }
            "link" | "linkplain" => {
                out.push_str(&format_javadoc_link(body.trim()));
            }
            _ => {
                out.push_str(body.trim());
            }
        }
        rest = &tag_start[close + 1..];
    }
    out.push_str(rest);
    out
}

fn find_matching_brace(s: &str) -> Option<usize> {
    let mut depth = 1usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn format_javadoc_link(body: &str) -> String {
    if body.is_empty() {
        return String::new();
    }
    // Format `com.example.Foo#bar(int) label` -> `label` or `Foo.bar(int)`.
    let mut split_idx = None;
    let mut paren_depth = 0usize;
    for (idx, ch) in body.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            c if c.is_whitespace() && paren_depth == 0 => {
                split_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let (target, label) = match split_idx {
        Some(idx) => (&body[..idx], body[idx..].trim()),
        None => (body, ""),
    };
    if !label.is_empty() {
        return label.to_owned();
    }
    if let Some(member) = target.strip_prefix('#') {
        return member.to_owned();
    }
    let (ty, member) = match target.split_once('#') {
        Some((t, m)) => (t, Some(m)),
        None => (target, None),
    };
    let short_ty = ty.rsplit('.').next().unwrap_or(ty);
    match member {
        Some(m) if !short_ty.is_empty() => format!("{short_ty}.{m}"),
        Some(m) => m.to_owned(),
        None => short_ty.to_owned(),
    }
}

fn strip_basic_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some(rel_end) = input[i + 1..].find('>')
        {
            let tag_raw = input[i + 1..i + 1 + rel_end].trim();
            // Only strip plausible HTML tags (letters or `/`), preserving generics like `List<String>` where `<String>` might appear in prose?
            // Note: `<p>`, `</p>`, `<br>`, `<br/>`, `<code>`, `</code>`, `<li>`, `<a ...>`, `<b>`, `<i>`, `<em>`, `<strong>`, `<pre>`, `<ul>`, `<ol>`
            let tag_name = tag_raw
                .trim_start_matches('/')
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("");
            if is_known_html_tag(tag_name) {
                if tag_name.eq_ignore_ascii_case("code") || tag_name.eq_ignore_ascii_case("tt") {
                    out.push('`');
                } else if tag_name.eq_ignore_ascii_case("li") && !tag_raw.starts_with('/') {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str("- ");
                } else if (tag_name.eq_ignore_ascii_case("p")
                    || tag_name.eq_ignore_ascii_case("br")
                    || tag_name.eq_ignore_ascii_case("div"))
                    && !out.is_empty()
                    && !out.ends_with('\n')
                {
                    out.push('\n');
                }
                i += rel_end + 2;
                continue;
            }
        }
        let ch_len = input[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&input[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn is_known_html_tag(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "p" | "br"
            | "code"
            | "tt"
            | "pre"
            | "b"
            | "strong"
            | "i"
            | "em"
            | "u"
            | "ul"
            | "ol"
            | "li"
            | "a"
            | "div"
            | "span"
            | "blockquote"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
    )
}

fn decode_html_entities(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

/// Resolves the module name containing `rel_path` by walking ancestor directories up to
/// `project_root` looking for `build.gradle.kts`, `build.gradle`, `pom.xml`, or `Cargo.toml`.
#[must_use]
pub fn resolve_workspace_module_name(
    project_root: Option<&Path>,
    rel_path: &Path,
) -> Option<String> {
    let abs = match project_root {
        Some(root) if rel_path.is_relative() => root.join(rel_path),
        _ => rel_path.to_path_buf(),
    };
    let mut dir = abs.parent();
    while let Some(current) = dir {
        let at_root = project_root.is_some_and(|root| current == root);
        let has_manifest = ["build.gradle.kts", "build.gradle", "pom.xml", "Cargo.toml"]
            .iter()
            .any(|file| current.join(file).is_file());
        if has_manifest {
            if at_root {
                if let Some(name) = read_root_manifest_name(current) {
                    return Some(name);
                }
            } else if let Some(name) = current.file_name().and_then(|n| n.to_str())
                && !name.is_empty()
            {
                return Some(name.to_owned());
            }
        }
        if at_root {
            break;
        }
        dir = current.parent();
    }

    project_root
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn read_root_manifest_name(root: &Path) -> Option<String> {
    let cargo = root.join("Cargo.toml");
    if cargo.is_file()
        && let Ok(text) = std::fs::read_to_string(&cargo)
    {
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("name")
                && let Some(val) = rest.trim_start().strip_prefix('=')
            {
                let name = val.trim().trim_matches(['"', '\'']);
                if !name.is_empty() {
                    return Some(name.to_owned());
                }
            }
        }
    }
    for gradle_settings in ["settings.gradle.kts", "settings.gradle"] {
        let path = root.join(gradle_settings);
        if path.is_file()
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("rootProject.name")
                    && let Some(val) = rest.trim_start().strip_prefix('=')
                {
                    let name = val.trim().trim_matches(['"', '\'']);
                    if !name.is_empty() {
                        return Some(name.to_owned());
                    }
                }
            }
        }
    }
    root.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Resolves Quick Documentation at `cursor_byte` using Level-1 workspace sources
/// (current file, `open_buffers`, and `workspace_files`) without `jdt.ls` or GPUI.
#[must_use]
pub fn resolve_local_hover_doc(
    snapshot: &BufferSnapshot,
    source_path: &Path,
    cursor_byte: usize,
    open_buffers: &[(PathBuf, String)],
    project_root: Option<&Path>,
    workspace_files: &[PathBuf],
) -> Option<LocalHoverDocResult> {
    let query = extract_symbol_query(snapshot, source_path, cursor_byte)?;
    let source_text = snapshot.text();
    let ident_range = query.ident_range.clone();

    // Step 1: check if the cursor is directly on a declaration in the current file.
    if !query.is_import_or_use
        && query.qualifier.is_none()
        && let Some(doc) = build_doc_for_direct_declaration(&query, &source_text, project_root)
    {
        return Some(LocalHoverDocResult { doc, ident_range });
    }

    // Step 2: resolve usages via `resolve_local_definition` (same file, open buffers, workspace).
    let hit = resolve_local_definition(
        &query,
        &source_text,
        open_buffers,
        project_root,
        workspace_files,
    )?;

    let owned_target;
    let target_text: &str = if hit.path == source_path {
        &source_text
    } else if let Some((_, buf)) = open_buffers.iter().find(|(p, _)| p == &hit.path) {
        buf
    } else {
        let disk_path = match project_root {
            Some(root) if hit.path.is_relative() => root.join(&hit.path),
            _ => hit.path.clone(),
        };
        owned_target = std::fs::read_to_string(&disk_path).ok()?;
        &owned_target
    };

    let target_lang = SourceLanguageKind::from_path(&hit.path);
    let lang = if target_lang == SourceLanguageKind::Unknown {
        query.language
    } else {
        target_lang
    };
    let doc = build_doc_at_location(
        &hit.path,
        target_text,
        hit.line,
        hit.column,
        &hit.symbol_name,
        lang,
        project_root,
    )?;

    Some(LocalHoverDocResult { doc, ident_range })
}

fn build_doc_for_direct_declaration(
    query: &SymbolQuery,
    source_text: &str,
    project_root: Option<&Path>,
) -> Option<HoverQuickDoc> {
    let (line_no, col) = byte_to_line_col(source_text, query.ident_range.start);
    let line_idx = line_no.checked_sub(1)?;
    let lines: Vec<&str> = source_text.lines().collect();
    let line = *lines.get(line_idx)?;
    let ident = &query.ident;
    let lang = query.language;

    let is_decl = classify_line_decl_kind(line, ident, lang).is_some()
        || match_param_decl_in_line(line, ident, lang).is_some()
        || match_local_var_decl_in_line(line, ident, lang).is_some();
    if !is_decl {
        return None;
    }

    build_doc_at_location(
        &query.source_path,
        source_text,
        line_no,
        col,
        ident,
        lang,
        project_root,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclCategory {
    Type(HoverSymbolKind),
    Callable(HoverSymbolKind),
    Field,
    Param,
    LocalVar,
}

fn classify_line_decl_kind(
    line: &str,
    ident: &str,
    lang: SourceLanguageKind,
) -> Option<DeclCategory> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return None;
    }
    let type_keywords: &[(&str, HoverSymbolKind)] = match lang {
        SourceLanguageKind::Java => &[
            ("@interface ", HoverSymbolKind::Annotation),
            ("interface ", HoverSymbolKind::Interface),
            ("enum ", HoverSymbolKind::Enum),
            ("record ", HoverSymbolKind::Record),
            ("class ", HoverSymbolKind::Class),
        ],
        SourceLanguageKind::Kotlin => &[
            ("annotation class ", HoverSymbolKind::Annotation),
            ("enum class ", HoverSymbolKind::Enum),
            ("data class ", HoverSymbolKind::Class),
            ("sealed class ", HoverSymbolKind::Class),
            ("value class ", HoverSymbolKind::Class),
            ("interface ", HoverSymbolKind::Interface),
            ("object ", HoverSymbolKind::Object),
            ("class ", HoverSymbolKind::Class),
            ("typealias ", HoverSymbolKind::Class),
        ],
        SourceLanguageKind::Rust => &[
            ("struct ", HoverSymbolKind::Class),
            ("enum ", HoverSymbolKind::Enum),
            ("trait ", HoverSymbolKind::Interface),
            ("mod ", HoverSymbolKind::Object),
            ("type ", HoverSymbolKind::Class),
        ],
        SourceLanguageKind::Sql | SourceLanguageKind::Unknown => &[],
    };
    for &(kw, kind) in type_keywords {
        if find_keyword_decl_in_line(line, kw, ident).is_some() {
            return Some(DeclCategory::Type(kind));
        }
    }

    let is_callable = match lang {
        SourceLanguageKind::Rust => find_keyword_decl_in_line(line, "fn ", ident).is_some(),
        SourceLanguageKind::Kotlin => find_keyword_decl_in_line(line, "fun ", ident).is_some(),
        SourceLanguageKind::Java => find_java_method_or_ctor_in_line(line, ident).is_some(),
        SourceLanguageKind::Sql | SourceLanguageKind::Unknown => false,
    };
    if is_callable {
        let kind = if lang == SourceLanguageKind::Java
            && ident.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && !line_has_return_type_before_name(line, ident)
        {
            HoverSymbolKind::Constructor
        } else {
            HoverSymbolKind::Method
        };
        return Some(DeclCategory::Callable(kind));
    }

    if is_field_decl_in_line(line, ident, lang) {
        return Some(DeclCategory::Field);
    }

    None
}

fn line_has_return_type_before_name(line: &str, name: &str) -> bool {
    let Some(idx) = line.find(name) else {
        return false;
    };
    let prefix = line[..idx].trim();
    if prefix.is_empty() {
        return false;
    }
    let last_word = prefix.split_whitespace().next_back().unwrap_or("");
    !matches!(
        last_word,
        "public" | "private" | "protected" | "static" | "final" | "synchronized"
    )
}

fn is_field_decl_in_line(line: &str, name: &str, lang: SourceLanguageKind) -> bool {
    let trimmed = line.trim_start();
    match lang {
        SourceLanguageKind::Rust => {
            find_keyword_decl_in_line(line, "const ", name).is_some()
                || find_keyword_decl_in_line(line, "static ", name).is_some()
                || {
                    let s = trimmed.strip_prefix("pub ").unwrap_or(trimmed).trim_start();
                    find_exact_ident_at_start(s, name).is_some()
                        && s[name.len()..].trim_start().starts_with(':')
                }
        }
        SourceLanguageKind::Kotlin => {
            find_keyword_decl_in_line(line, "val ", name).is_some()
                || find_keyword_decl_in_line(line, "var ", name).is_some()
        }
        SourceLanguageKind::Java => {
            let s = strip_java_field_modifiers(trimmed);
            match_java_type_and_name(s, name).is_some_and(|pos| {
                let after = s[pos + name.len()..].trim_start();
                after.starts_with('=') || after.starts_with(';')
            })
        }
        SourceLanguageKind::Sql | SourceLanguageKind::Unknown => false,
    }
}

fn strip_java_field_modifiers(trimmed: &str) -> &str {
    let mut s = trimmed;
    loop {
        let next = s
            .strip_prefix("public ")
            .or_else(|| s.strip_prefix("private "))
            .or_else(|| s.strip_prefix("protected "))
            .or_else(|| s.strip_prefix("static "))
            .or_else(|| s.strip_prefix("final "))
            .or_else(|| s.strip_prefix("transient "))
            .or_else(|| s.strip_prefix("volatile "))
            .map(str::trim_start);
        match next {
            Some(n) => s = n,
            None => return s,
        }
    }
}

fn build_doc_at_location(
    rel_path: &Path,
    target_text: &str,
    line_1based: usize,
    column_1based: usize,
    symbol_name: &str,
    lang: SourceLanguageKind,
    project_root: Option<&Path>,
) -> Option<HoverQuickDoc> {
    let lines: Vec<&str> = target_text.lines().collect();
    let decl_idx = line_1based.checked_sub(1)?;
    let line = *lines.get(decl_idx)?;

    let (package_name, _) = parse_package_and_imports(target_text, lang);
    let enclosing_types = enclosing_type_chain(&lines, decl_idx, lang);

    // Determine declaration category (preferring parameter / local var when inside a function body).
    let category = if let Some(cat) = classify_line_decl_kind(line, symbol_name, lang) {
        // Distinguish Java class field vs local variable by brace/type-chain depth.
        if matches!(cat, DeclCategory::Field)
            && lang == SourceLanguageKind::Java
            && is_inside_method_body(&lines, decl_idx, lang)
        {
            DeclCategory::LocalVar
        } else {
            cat
        }
    } else if match_param_decl_in_line(line, symbol_name, lang).is_some() {
        DeclCategory::Param
    } else if match_local_var_decl_in_line(line, symbol_name, lang).is_some() {
        DeclCategory::LocalVar
    } else {
        DeclCategory::Field
    };

    let (kind, package_or_container, fqcn) = match category {
        DeclCategory::Type(k) => {
            let fqcn = match &package_name {
                Some(pkg) => format!("{pkg}.{symbol_name}"),
                None => symbol_name.to_owned(),
            };
            (k, package_name.clone(), Some(fqcn))
        }
        DeclCategory::Callable(k) => {
            let container = format_container_fqcn(package_name.as_deref(), &enclosing_types);
            let fqcn = container
                .as_ref()
                .map(|c| format!("{c}.{symbol_name}"))
                .or_else(|| Some(symbol_name.to_owned()));
            (k, container, fqcn)
        }
        DeclCategory::Field => {
            let container = format_container_fqcn(package_name.as_deref(), &enclosing_types);
            let fqcn = container
                .as_ref()
                .map(|c| format!("{c}.{symbol_name}"))
                .or_else(|| Some(symbol_name.to_owned()));
            (HoverSymbolKind::Field, container, fqcn)
        }
        DeclCategory::Param => (HoverSymbolKind::Parameter, None, None),
        DeclCategory::LocalVar => (HoverSymbolKind::LocalVar, None, None),
    };

    let signature = extract_declaration_signature(&lines, decl_idx, symbol_name, category, lang);
    let signature_tokens = tokenize_signature(&signature);
    let javadoc = if matches!(category, DeclCategory::Param | DeclCategory::LocalVar) {
        None
    } else {
        parse_doc_comment(&lines, decl_idx)
    };
    let origin = resolve_workspace_module_name(project_root, rel_path).map(|name| {
        HoverDocOrigin::WorkspaceModule {
            name,
            rel_path: rel_path.to_path_buf(),
        }
    });

    Some(HoverQuickDoc {
        symbol_name: symbol_name.to_owned(),
        kind,
        package_or_container,
        fqcn,
        signature,
        signature_tokens,
        javadoc,
        origin,
        source_target: Some(HoverJumpTarget::WorkspaceFile {
            rel_path: rel_path.to_path_buf(),
            line: line_1based,
            column: column_1based,
        }),
    })
}

fn format_container_fqcn(package_name: Option<&str>, enclosing_types: &[String]) -> Option<String> {
    if enclosing_types.is_empty() {
        return package_name.map(str::to_owned);
    }
    let types_joined = enclosing_types.join(".");
    Some(match package_name {
        Some(pkg) if !pkg.is_empty() => format!("{pkg}.{types_joined}"),
        _ => types_joined,
    })
}

fn enclosing_type_chain(
    lines: &[&str],
    target_line_idx: usize,
    lang: SourceLanguageKind,
) -> Vec<String> {
    let mut stack: Vec<(String, isize)> = Vec::new();
    let mut depth: isize = 0;

    for (idx, line) in lines.iter().enumerate() {
        if idx >= target_line_idx {
            break;
        }
        let trimmed = line.trim();
        if let Some(type_name) = extract_any_type_decl_name(trimmed, lang) {
            let (opens, closes) = count_braces(line);
            let next_depth = depth + opens - closes;
            if opens > 0 && next_depth > depth {
                stack.push((type_name, depth + 1));
            }
            depth = next_depth;
        } else {
            let (opens, closes) = count_braces(line);
            depth += opens - closes;
        }
        while let Some((_, open_depth)) = stack.last() {
            if depth < *open_depth {
                stack.pop();
            } else {
                break;
            }
        }
    }

    stack.into_iter().map(|(name, _)| name).collect()
}

fn extract_any_type_decl_name(trimmed: &str, lang: SourceLanguageKind) -> Option<String> {
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return None;
    }
    let keywords: &[&str] = match lang {
        SourceLanguageKind::Java => &["class ", "interface ", "enum ", "record ", "@interface "],
        SourceLanguageKind::Kotlin => &[
            "class ",
            "interface ",
            "object ",
            "enum class ",
            "data class ",
            "sealed class ",
            "value class ",
        ],
        SourceLanguageKind::Rust => &["struct ", "enum ", "trait ", "impl "],
        SourceLanguageKind::Sql | SourceLanguageKind::Unknown => &[],
    };
    for kw in keywords {
        if let Some(pos) = trimmed.find(kw) {
            let before_ok = trimmed[..pos]
                .chars()
                .next_back()
                .is_none_or(|c| !is_ident_char(c));
            if !before_ok {
                continue;
            }
            let after = trimmed[pos + kw.len()..].trim_start();
            let name: String = after.chars().take_while(|c| is_ident_char(*c)).collect();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

fn is_inside_method_body(lines: &[&str], target_line_idx: usize, lang: SourceLanguageKind) -> bool {
    // Inside Java/Kotlin, a class body sits at brace depth 1 (or N for nested types).
    // If the nearest enclosing brace-opened header before `target_line_idx` is a callable or
    // control-flow statement rather than a type header, it's a local variable.
    let mut depth: isize = 0;
    let mut scope_kinds: Vec<(bool, isize)> = Vec::new(); // (is_type_scope, open_depth)

    for (idx, line) in lines.iter().enumerate() {
        if idx >= target_line_idx {
            break;
        }
        let trimmed = line.trim();
        let is_type = extract_any_type_decl_name(trimmed, lang).is_some();
        let (opens, closes) = count_braces(line);
        if opens > closes {
            scope_kinds.push((is_type, depth + 1));
        }
        depth += opens - closes;
        while let Some((_, open_depth)) = scope_kinds.last() {
            if depth < *open_depth {
                scope_kinds.pop();
            } else {
                break;
            }
        }
    }

    matches!(scope_kinds.last(), Some((false, _)))
}

fn extract_declaration_signature(
    lines: &[&str],
    decl_idx: usize,
    symbol_name: &str,
    category: DeclCategory,
    lang: SourceLanguageKind,
) -> String {
    let line = lines.get(decl_idx).copied().unwrap_or("");
    if category == DeclCategory::Param {
        return extract_param_signature(line, symbol_name, lang);
    }

    let max_lookahead = match category {
        DeclCategory::Type(_) => 10,
        DeclCategory::Callable(_) => 12,
        DeclCategory::Field | DeclCategory::LocalVar => 4,
        DeclCategory::Param => 1,
    };

    let mut joined = String::new();
    let end_idx = (decl_idx + max_lookahead).min(lines.len());
    for (offset, raw) in lines[decl_idx..end_idx].iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() && offset > 0 {
            break;
        }
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(t);

        if let Some(cut) = find_signature_terminator(&joined, category) {
            joined.truncate(cut);
            break;
        }
    }

    collapse_whitespace(joined.trim().trim_end_matches(['{', ';']).trim())
}

fn find_signature_terminator(text: &str, category: DeclCategory) -> Option<usize> {
    let mut paren = 0usize;
    let mut angle = 0usize;
    let mut in_str = false;
    let mut quote = b'"';
    let mut escape = false;
    let bytes = text.as_bytes();

    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == quote {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => {
                in_str = true;
                quote = b;
            }
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b';' if paren == 0 && angle == 0 => return Some(i),
            b'{' if paren == 0
                && angle == 0
                && !matches!(category, DeclCategory::Field | DeclCategory::LocalVar) =>
            {
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

fn extract_param_signature(line: &str, symbol_name: &str, lang: SourceLanguageKind) -> String {
    if let Some(open) = line.find('(') {
        let close = line[open + 1..]
            .find(')')
            .map_or(line.len(), |i| open + 1 + i);
        let inside = &line[open + 1..close];
        for part in crate::navigation::resolver::split_top_level_commas(inside) {
            let trimmed = part.trim();
            if match_param_decl_in_line(&format!("({trimmed})"), symbol_name, lang).is_some() {
                return collapse_whitespace(trimmed);
            }
        }
    }
    collapse_whitespace(line.trim())
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            prev_ws = false;
            out.push(ch);
        }
    }
    out.trim_end().to_owned()
}

/// Parses LSP `textDocument/hover` Markdown/plain contents into a structured [`HoverJavadoc`]
/// and optional extracted signature line (`KOVA-075`).
#[must_use]
pub fn parse_lsp_hover_markdown(raw: &str) -> (Option<String>, Option<HoverJavadoc>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }

    // `jdt.ls` commonly formats hover responses as:
    // ```java\npublic interface Foo\n```\nSummary text...
    let mut signature: Option<String> = None;
    let mut body = trimmed;

    if let Some(after_open) = trimmed.strip_prefix("```")
        && let Some(nl) = after_open.find('\n')
        && let Some(close) = after_open[nl + 1..].find("```")
    {
        let code = after_open[nl + 1..nl + 1 + close].trim();
        if !code.is_empty() {
            signature = Some(collapse_whitespace(code));
        }
        body = after_open[nl + 1 + close + 3..].trim();
    }

    if body.is_empty() {
        return (signature, None);
    }

    // Parse common Markdown Javadoc sections (`**Parameters:**`, `**Returns:**`, `**Throws:**`)
    // if present, otherwise store cleaned text in `summary` / `raw_markdown`.
    let cleaned_body = body.replace("\r\n", "\n");
    let javadoc = parse_lsp_markdown_sections(&cleaned_body);
    (signature, Some(javadoc))
}

fn parse_lsp_markdown_sections(body: &str) -> HoverJavadoc {
    enum Section {
        Summary,
        Params,
        Returns,
        Throws,
        Deprecated,
    }

    let mut summary_lines: Vec<String> = Vec::new();
    let mut params: Vec<(String, String)> = Vec::new();
    let mut returns: Option<String> = None;
    let mut throws: Vec<(String, String)> = Vec::new();
    let mut deprecated: Option<String> = None;
    let mut section = Section::Summary;

    for line in body.lines() {
        let t = line.trim();
        if t == "---" || t == "***" {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        if lower == "**parameters:**" || lower == "parameters:" || lower == "**params:**" {
            section = Section::Params;
            continue;
        }
        if lower == "**returns:**" || lower == "returns:" {
            section = Section::Returns;
            continue;
        }
        if lower == "**throws:**" || lower == "throws:" {
            section = Section::Throws;
            continue;
        }
        if lower.starts_with("**deprecated") || lower.starts_with("deprecated:") {
            section = Section::Deprecated;
            let rest = t
                .trim_start_matches('*')
                .trim_start_matches("Deprecated")
                .trim_start_matches("deprecated")
                .trim_start_matches(':')
                .trim_start_matches('*')
                .trim();
            if !rest.is_empty() {
                deprecated = Some(rest.to_owned());
            }
            continue;
        }

        match section {
            Section::Summary => summary_lines.push(clean_inline_javadoc(t)),
            Section::Params => {
                if let Some((name, desc)) = parse_markdown_bullet_pair(t) {
                    params.push((name, clean_inline_javadoc(&desc)));
                } else if !t.is_empty()
                    && let Some((_, desc)) = params.last_mut()
                {
                    append_continuation(desc, &clean_inline_javadoc(t));
                }
            }
            Section::Returns => {
                if !t.is_empty() {
                    let target = returns.get_or_insert_with(String::new);
                    append_continuation(target, &clean_inline_javadoc(t));
                }
            }
            Section::Throws => {
                if let Some((exc, desc)) = parse_markdown_bullet_pair(t) {
                    throws.push((exc, clean_inline_javadoc(&desc)));
                } else if !t.is_empty()
                    && let Some((_, desc)) = throws.last_mut()
                {
                    append_continuation(desc, &clean_inline_javadoc(t));
                }
            }
            Section::Deprecated => {
                if !t.is_empty() {
                    let target = deprecated.get_or_insert_with(String::new);
                    append_continuation(target, &clean_inline_javadoc(t));
                }
            }
        }
    }

    let summary = normalize_paragraphs(&summary_lines);
    let raw_markdown = (summary.is_empty()
        && params.is_empty()
        && returns.is_none()
        && throws.is_empty()
        && deprecated.is_none())
    .then(|| body.to_owned());

    HoverJavadoc {
        summary,
        params,
        returns,
        throws,
        deprecated,
        raw_markdown,
    }
}

fn parse_markdown_bullet_pair(line: &str) -> Option<(String, String)> {
    let s = line
        .trim_start_matches(['-', '*', '+'])
        .trim_start()
        .trim_start_matches("**")
        .trim_start_matches('`');
    if s.is_empty() {
        return None;
    }
    // Match `name` — desc, `name`: desc, **name** desc
    if let Some((lhs, rhs)) = s
        .split_once("**")
        .or_else(|| s.split_once('`'))
        .or_else(|| s.split_once(" - "))
        .or_else(|| s.split_once(": "))
    {
        let name = lhs.trim();
        let desc = rhs.trim().trim_start_matches([':', '-', '—', '–']).trim();
        if !name.is_empty() {
            return Some((name.to_owned(), desc.to_owned()));
        }
    }
    let (name, desc) = split_first_word(s);
    (!name.is_empty()).then(|| (name.to_owned(), desc.to_owned()))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "tests assert directly on resolved hover documentation payloads"
    )]

    use std::fs;
    use std::path::PathBuf;

    use kova_buffer::Buffer;

    use super::*;

    #[test]
    fn parse_doc_comment_extracts_summary_tags_and_inline_markup() {
        let src = "\
package com.example;

/**
 * Persists a {@link CollectedPayment} using {@code JpaRepository#save}.
 * <p>
 * Second paragraph with <code>inline</code> text.
 *
 * @param payment the payment entity to save
 * @return the saved entity
 * @throws IllegalArgumentException when payment is null
 * @deprecated use saveAll instead
 */
@Override
@Transactional
public CollectedPayment save(CollectedPayment payment) {
    return payment;
}
";
        let lines: Vec<&str> = src.lines().collect();
        let decl_idx = lines
            .iter()
            .position(|l| l.contains("public CollectedPayment save"))
            .unwrap();
        let doc = parse_doc_comment(&lines, decl_idx).expect("Javadoc should parse");
        assert!(
            doc.summary
                .contains("Persists a CollectedPayment using `JpaRepository#save`.")
        );
        assert!(doc.summary.contains("Second paragraph with `inline` text."));
        assert_eq!(
            doc.params,
            vec![(
                "payment".to_owned(),
                "the payment entity to save".to_owned()
            )]
        );
        assert_eq!(doc.returns.as_deref(), Some("the saved entity"));
        assert_eq!(
            doc.throws,
            vec![(
                "IllegalArgumentException".to_owned(),
                "when payment is null".to_owned()
            )]
        );
        assert_eq!(doc.deprecated.as_deref(), Some("use saveAll instead"));
    }

    #[test]
    fn resolves_interface_without_javadoc_and_detects_gradle_module() {
        let dir = tempfile::tempdir().unwrap();
        let mod_dir = dir.path().join("kitchen-management-api");
        let pkg_dir =
            mod_dir.join("src/main/java/com/kitopi/api/kitchenmanagement/domain/accounting");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(mod_dir.join("build.gradle.kts"), "plugins { java }\n").unwrap();

        let iface_rel = PathBuf::from(
            "kitchen-management-api/src/main/java/com/kitopi/api/kitchenmanagement/domain/accounting/CollectedPaymentRepository.java",
        );
        let iface_src = "\
package com.kitopi.api.kitchenmanagement.domain.accounting;

public interface CollectedPaymentRepository {
    void save();
}
";
        fs::write(dir.path().join(&iface_rel), iface_src).unwrap();

        let caller_rel = PathBuf::from(
            "kitchen-management-api/src/main/java/com/kitopi/api/kitchenmanagement/service/AccountingService.java",
        );
        let caller_src = "\
package com.kitopi.api.kitchenmanagement.service;

import com.kitopi.api.kitchenmanagement.domain.accounting.CollectedPaymentRepository;

public class AccountingService {
    private final CollectedPaymentRepository repository;
}
";
        let snap = Buffer::from_text(caller_src).snapshot();
        let cursor = caller_src
            .rfind("CollectedPaymentRepository")
            .expect("usage present");

        let res = resolve_local_hover_doc(
            &snap,
            &caller_rel,
            cursor,
            &[],
            Some(dir.path()),
            std::slice::from_ref(&iface_rel),
        )
        .expect("type hover should resolve");

        assert_eq!(res.doc.symbol_name, "CollectedPaymentRepository");
        assert_eq!(res.doc.kind, HoverSymbolKind::Interface);
        assert_eq!(
            res.doc.package_or_container.as_deref(),
            Some("com.kitopi.api.kitchenmanagement.domain.accounting")
        );
        assert_eq!(
            res.doc.signature,
            "public interface CollectedPaymentRepository"
        );
        assert!(res.doc.javadoc.is_none());
        assert_eq!(
            res.doc.origin,
            Some(HoverDocOrigin::WorkspaceModule {
                name: "kitchen-management-api".to_owned(),
                rel_path: iface_rel,
            })
        );
        assert_ne!(
            res.doc.signature_tokens.len(),
            0,
            "signature should produce highlight spans"
        );
    }

    #[test]
    fn resolves_method_with_javadoc_and_local_variable() {
        let src = "\
package com.example;

public class OrderService {
    /**
     * Creates a new order.
     * @param id order identifier
     * @return created order id
     */
    public String createOrder(String id) {
        String prefix = \"ORD-\";
        return createOrder(prefix);
    }
}
";
        let path = PathBuf::from("src/OrderService.java");
        let snap = Buffer::from_text(src).snapshot();

        // Hover on `createOrder` call.
        let call_cursor = src.rfind("createOrder").unwrap();
        let method_res =
            resolve_local_hover_doc(&snap, &path, call_cursor, &[], None, &[]).unwrap();
        assert_eq!(method_res.doc.kind, HoverSymbolKind::Method);
        assert_eq!(
            method_res.doc.package_or_container.as_deref(),
            Some("com.example.OrderService")
        );
        assert_eq!(
            method_res.doc.signature,
            "public String createOrder(String id)"
        );
        let jdoc = method_res.doc.javadoc.expect("method has javadoc");
        assert_eq!(jdoc.summary, "Creates a new order.");
        assert_eq!(
            jdoc.params,
            vec![("id".to_owned(), "order identifier".to_owned())]
        );
        assert_eq!(jdoc.returns.as_deref(), Some("created order id"));

        // Hover on `prefix` usage.
        let var_cursor = src.rfind("prefix").unwrap();
        let var_res = resolve_local_hover_doc(&snap, &path, var_cursor, &[], None, &[]).unwrap();
        assert_eq!(var_res.doc.kind, HoverSymbolKind::LocalVar);
        assert_eq!(var_res.doc.package_or_container, None);
        assert!(var_res.doc.signature.contains("String prefix"));
    }

    #[test]
    fn resolves_field_on_declaration_and_usage() {
        let src = "\
package com.example;

public class Service {
    /** Payment repository handle. */
    private final PaymentRepo repo;

    public void run() {
        repo.toString();
    }
}
";
        let path = PathBuf::from("src/Service.java");
        let snap = Buffer::from_text(src).snapshot();

        // Directly on declaration `repo`.
        let decl_pos = src.find("repo;").unwrap();
        let decl_doc = resolve_local_hover_doc(&snap, &path, decl_pos, &[], None, &[]).unwrap();
        assert_eq!(decl_doc.doc.kind, HoverSymbolKind::Field);
        assert_eq!(
            decl_doc.doc.package_or_container.as_deref(),
            Some("com.example.Service")
        );
        assert_eq!(decl_doc.doc.signature, "private final PaymentRepo repo");
        assert_eq!(
            decl_doc.doc.javadoc.as_ref().map(|j| j.summary.as_str()),
            Some("Payment repository handle.")
        );

        // On usage `repo`.
        let use_pos = src.rfind("repo").unwrap();
        let use_doc = resolve_local_hover_doc(&snap, &path, use_pos, &[], None, &[]).unwrap();
        assert_eq!(use_doc.doc.signature, "private final PaymentRepo repo");
    }

    #[test]
    fn tokenize_signature_highlights_keywords_types_and_functions() {
        let sig = "public interface List<E> extends Collection<E>";
        let spans = tokenize_signature(sig);
        let tokens: Vec<(&str, HoverSignatureTokenKind)> = spans
            .iter()
            .map(|s| (&sig[s.range.clone()], s.kind))
            .collect();
        assert!(tokens.contains(&("public", HoverSignatureTokenKind::Keyword)));
        assert!(tokens.contains(&("interface", HoverSignatureTokenKind::Keyword)));
        assert!(tokens.contains(&("List", HoverSignatureTokenKind::Type)));
        assert!(tokens.contains(&("extends", HoverSignatureTokenKind::Keyword)));
        assert!(tokens.contains(&("Collection", HoverSignatureTokenKind::Type)));
    }
}
