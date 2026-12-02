//! Headless Parameter Info model, call-site extractor, signature parser, and Level-1 resolver
//! (`KOVA-077`).
//!
//! Operates purely on [`BufferSnapshot`] and plain UTF-8 source text with zero GPUI or `tokio`
//! dependencies.

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Instant;

use kova_buffer::BufferSnapshot;

use crate::completion::jdk_fallback::lookup_jdk_fallback;
use crate::completion::resolver::{
    ReceiverTarget, resolve_local_completion_with_options, resolve_receiver_target,
};
use crate::completion::{
    CompletionContext, CompletionSeparator, CompletionTriggerKind, extract_receiver_expression,
};
use crate::navigation::SourceLanguageKind;
use crate::navigation::resolver::{
    ImportEntry, LEVEL1_SCAN_BUDGET, count_braces, find_keyword_decl_in_line, is_ident_char,
    is_ident_start, is_ignored_path, parse_package_and_imports, split_top_level_commas,
};

/// Maximum bytes scanned backwards from `cursor_byte` when locating an enclosing call site.
const CALL_SITE_BACKWARD_WINDOW_BYTES: usize = 16 * 1024;
/// Maximum bytes scanned forward from `open_paren_byte + 1` to locate the matching `)`.
const CALL_SITE_FORWARD_WINDOW_BYTES: usize = 16 * 1024;

/// Placeholder label shown for 0-parameter overloads (matching `IntelliJ`).
pub const NO_PARAMETERS_LABEL: &str = "<no parameters>";

/// Extracted call-site context around `cursor_byte` (`KOVA-077` FR-1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSiteContext {
    /// Source language detected from `source_path`.
    pub language: SourceLanguageKind,
    /// Invoked method, function, or constructor type name (e.g. `compare`, `ArrayList`).
    pub call_name: String,
    /// Optional receiver/qualifier expression preceding `.` or `::` (`"Objects"`, `"System.out"`).
    pub qualifier: Option<String>,
    /// Whether the call is an explicit constructor invocation (`new Type(...)`).
    pub is_constructor: bool,
    /// UTF-8 byte offset of the innermost enclosing `(`.
    pub open_paren_byte: usize,
    /// UTF-8 byte offset of the matching `)`, when present within the scan window.
    pub close_paren_byte: Option<usize>,
    /// 0-based active parameter index (count of top-level commas between `open_paren_byte + 1`
    /// and `cursor_byte`).
    pub active_param_index: usize,
    /// Declared `package` in Java/Kotlin, if any.
    pub package_name: Option<String>,
    /// Parsed `import` / `use` entries in the active source file.
    pub imports: Vec<ImportEntry>,
}

/// One parsed parameter inside [`ParameterInfoSignature::display`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterSpec {
    /// Parameter declaration text (e.g. `"Object a"`, `"Comparator<? super Object> c"`).
    pub label: String,
    /// UTF-8 byte range of this parameter inside [`ParameterInfoSignature::display`].
    pub range: Range<usize>,
}

/// One method/constructor overload displayed in the Parameter Info tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterInfoSignature {
    /// Formatted parameter list (`"Object a, Object b, Comparator<? super Object> c"` or
    /// `"<no parameters>"`).
    pub display: String,
    /// Individual parameter ranges inside [`Self::display`] (empty for `<no parameters>`).
    pub params: Vec<ParameterSpec>,
    /// Whether the final parameter accepts variable arguments (`...` / `vararg`).
    pub is_varargs: bool,
    /// Whether this overload is marked `@Deprecated` / `#[deprecated]`.
    pub is_deprecated: bool,
}

impl ParameterInfoSignature {
    /// Builds a [`ParameterInfoSignature`] from pre-split parameter labels (e.g. from LSP
    /// `ParameterInformation`).
    #[must_use]
    pub fn from_param_labels(labels: &[String], is_deprecated: bool) -> Self {
        let cleaned: Vec<String> = labels
            .iter()
            .map(|l| collapse_whitespace(l.trim()))
            .filter(|l| !l.is_empty() && l != NO_PARAMETERS_LABEL)
            .collect();
        if cleaned.is_empty() {
            return Self {
                display: NO_PARAMETERS_LABEL.to_owned(),
                params: Vec::new(),
                is_varargs: false,
                is_deprecated,
            };
        }
        let mut display = String::new();
        let mut params = Vec::with_capacity(cleaned.len());
        for (idx, label) in cleaned.iter().enumerate() {
            if idx > 0 {
                display.push_str(", ");
            }
            let start = display.len();
            display.push_str(label);
            let end = display.len();
            params.push(ParameterSpec {
                label: label.clone(),
                range: start..end,
            });
        }
        let is_varargs = params
            .last()
            .is_some_and(|last| is_varargs_param(&last.label));
        Self {
            display,
            params,
            is_varargs,
            is_deprecated,
        }
    }
}

/// Parses a parameter list string such as `"(T a, T b, Comparator<? super T> c)"` or `"()"` into a
/// [`ParameterInfoSignature`] with exact parameter byte ranges (`is_deprecated = false`).
#[must_use]
pub fn parse_signature_params(params_sig: &str) -> ParameterInfoSignature {
    parse_signature_params_with_flags(params_sig, false)
}

/// Same as [`parse_signature_params`], attaching the overload's deprecation flag.
#[must_use]
pub fn parse_signature_params_with_flags(
    params_sig: &str,
    is_deprecated: bool,
) -> ParameterInfoSignature {
    let trimmed = params_sig.trim();
    let inner = if let Some(stripped) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
    {
        stripped.trim()
    } else {
        trimmed
    };
    if inner.is_empty() || inner == "void" || inner == NO_PARAMETERS_LABEL {
        return ParameterInfoSignature {
            display: NO_PARAMETERS_LABEL.to_owned(),
            params: Vec::new(),
            is_varargs: false,
            is_deprecated,
        };
    }

    let parts: Vec<String> = split_top_level_commas(inner)
        .into_iter()
        .map(|p| collapse_whitespace(p.trim()))
        .filter(|p| !p.is_empty())
        .collect();

    ParameterInfoSignature::from_param_labels(&parts, is_deprecated)
}

/// Extracts the innermost enclosing call site around `cursor_byte` (`KOVA-077` FR-1).
///
/// Counts top-level commas in `open_paren_byte..cursor_byte`, ignoring commas inside nested
/// `(...)`, `[...]`, `{...}`, balanced generic `<...>`, string/char literals, and comments,
/// while treating standalone comparison operators (`a < b, c`) as non-nesting.
#[must_use]
pub fn extract_call_site(
    snapshot: &BufferSnapshot,
    source_path: &Path,
    cursor_byte: usize,
) -> Option<CallSiteContext> {
    let language = SourceLanguageKind::from_path(source_path);
    if matches!(
        language,
        SourceLanguageKind::Sql | SourceLanguageKind::Unknown
    ) {
        return None;
    }

    let len = snapshot.len_bytes();
    let cursor = snapshot.clamp_byte_to_char_boundary(cursor_byte.min(len));
    if cursor == 0 {
        return None;
    }

    let raw_start = cursor.saturating_sub(CALL_SITE_BACKWARD_WINDOW_BYTES);
    let window_start = snap_window_start_to_line(snapshot, raw_start);
    let forward_end = snapshot.clamp_byte_to_char_boundary(
        cursor
            .saturating_add(CALL_SITE_FORWARD_WINDOW_BYTES)
            .min(len),
    );

    let prefix_text = snapshot.slice_bytes(window_start..cursor).ok()?.to_string();
    let forward_text = snapshot
        .slice_bytes(window_start..forward_end)
        .ok()?
        .to_string();

    let rel_cursor = cursor.saturating_sub(window_start);
    let (open_rel, active_param_index) = find_innermost_call_paren(&forward_text, rel_cursor)?;
    let open_paren_byte = window_start + open_rel;

    let before_open = &prefix_text[..open_rel];
    let (call_name, qualifier, is_constructor) =
        parse_call_target_before_paren(before_open, language)?;

    let close_rel = find_matching_close_paren(&forward_text, open_rel);
    let close_paren_byte = close_rel.map(|r| window_start + r);

    let full_text = snapshot.text();
    let (package_name, imports) = parse_package_and_imports(&full_text, language);

    Some(CallSiteContext {
        language,
        call_name,
        qualifier,
        is_constructor,
        open_paren_byte,
        close_paren_byte,
        active_param_index,
        package_name,
        imports,
    })
}

/// Finds the matching closing `)` byte offset for an opening `(` at `open_paren_byte`,
/// respecting strings, char literals, comments, and nested parentheses.
#[must_use]
pub fn matching_close_paren_at(snapshot: &BufferSnapshot, open_paren_byte: usize) -> Option<usize> {
    let len = snapshot.len_bytes();
    if open_paren_byte >= len {
        return None;
    }
    let open_ch = snapshot
        .slice_bytes(open_paren_byte..open_paren_byte + 1)
        .ok()?;
    if open_ch != "(" {
        return None;
    }
    let forward_end = snapshot.clamp_byte_to_char_boundary(
        open_paren_byte
            .saturating_add(CALL_SITE_FORWARD_WINDOW_BYTES)
            .min(len),
    );
    let slice = snapshot
        .slice_bytes(open_paren_byte..forward_end)
        .ok()?
        .to_string();
    find_matching_close_paren(&slice, 0).map(|rel| open_paren_byte + rel)
}

fn snap_window_start_to_line(snapshot: &BufferSnapshot, raw_start: usize) -> usize {
    if raw_start == 0 {
        return 0;
    }
    let clamped = snapshot.clamp_byte_to_char_boundary(raw_start);
    snapshot
        .byte_to_point(clamped)
        .map_or(0, |pt| snapshot.rope().line_to_byte(pt.row))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanFrame {
    Paren { byte_pos: usize, comma_count: usize },
    Bracket,
    Brace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ParenLexState {
    #[default]
    Normal,
    LineComment,
    BlockComment,
    DoubleQuote,
    SingleQuote,
}

impl ParenLexState {
    /// Advances `i` when inside a comment/string or entering one; returns `true` if `i` moved.
    fn step_comment_or_string(&mut self, bytes: &[u8], limit: usize, i: &mut usize) -> bool {
        let b = bytes[*i];
        match self {
            Self::LineComment => {
                if b == b'\n' {
                    *self = Self::Normal;
                }
                *i += 1;
                true
            }
            Self::BlockComment => {
                if b == b'*' && bytes.get(*i + 1) == Some(&b'/') {
                    *self = Self::Normal;
                    *i += 2;
                } else {
                    *i += 1;
                }
                true
            }
            Self::DoubleQuote => {
                if b == b'\\' {
                    *i = (*i + 2).min(limit);
                    return true;
                }
                if b == b'"' {
                    *self = Self::Normal;
                }
                *i += 1;
                true
            }
            Self::SingleQuote => {
                if b == b'\\' {
                    *i = (*i + 2).min(limit);
                    return true;
                }
                if b == b'\'' {
                    *self = Self::Normal;
                }
                *i += 1;
                true
            }
            Self::Normal => {
                if b == b'/' && bytes.get(*i + 1) == Some(&b'/') {
                    *self = Self::LineComment;
                    *i += 2;
                    true
                } else if b == b'/' && bytes.get(*i + 1) == Some(&b'*') {
                    *self = Self::BlockComment;
                    *i += 2;
                    true
                } else if b == b'"' {
                    *self = Self::DoubleQuote;
                    *i += 1;
                    true
                } else if b == b'\'' {
                    *self = Self::SingleQuote;
                    *i += 1;
                    true
                } else {
                    false
                }
            }
        }
    }
}

/// Scans `text[..rel_cursor]` (using `text` for forward generic `<...>` lookahead) to find the
/// innermost unclosed `(` and the number of top-level commas between it and `rel_cursor`.
fn find_innermost_call_paren(text: &str, rel_cursor: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let limit = rel_cursor.min(bytes.len());
    let mut stack: Vec<ScanFrame> = Vec::new();
    let mut lex = ParenLexState::default();
    let mut skip_commas_until: Option<usize> = None;
    let mut i = 0usize;

    while i < limit {
        if lex.step_comment_or_string(bytes, limit, &mut i) {
            continue;
        }
        if let Some(until) = skip_commas_until
            && i >= until
        {
            skip_commas_until = None;
        }

        match bytes[i] {
            b'(' => stack.push(ScanFrame::Paren {
                byte_pos: i,
                comma_count: 0,
            }),
            b'[' => stack.push(ScanFrame::Bracket),
            b'{' => stack.push(ScanFrame::Brace),
            b')' => {
                while let Some(frame) = stack.pop() {
                    if matches!(frame, ScanFrame::Paren { .. }) {
                        break;
                    }
                }
            }
            b']' if matches!(stack.last(), Some(ScanFrame::Bracket)) => {
                stack.pop();
            }
            b'}' => {
                while let Some(frame) = stack.pop() {
                    if matches!(frame, ScanFrame::Brace) {
                        break;
                    }
                }
            }
            b';' if matches!(stack.last(), Some(ScanFrame::Paren { .. })) => {
                stack.clear();
            }
            b'<' if skip_commas_until.is_none() => {
                if let Some(close_angle) = match_balanced_generic_angles(bytes, i) {
                    if close_angle < limit {
                        i = close_angle + 1;
                        continue;
                    }
                    skip_commas_until = Some(close_angle + 1);
                }
            }
            b',' if skip_commas_until.is_none() => {
                if let Some(ScanFrame::Paren { comma_count, .. }) = stack.last_mut() {
                    *comma_count += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    if matches!(
        lex,
        ParenLexState::LineComment | ParenLexState::BlockComment
    ) {
        return None;
    }

    match stack.last() {
        Some(ScanFrame::Paren {
            byte_pos,
            comma_count,
        }) => Some((*byte_pos, *comma_count)),
        _ => None,
    }
}

/// Checks whether `bytes[start] == b'<'` opens a balanced generic type argument list `<...>`
/// (e.g. `<String, List<Integer>>`) rather than a comparison/shift operator (`a < b`, `a << b`,
/// `a <= b`). Returns the byte index of the closing `>` when balanced.
fn match_balanced_generic_angles(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    if matches!(bytes.get(start + 1), Some(b'=' | b'<' | b'-')) {
        return None;
    }
    let prev = bytes[..start]
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|idx| bytes[idx]);
    // Generics follow an identifier (`Map<...>`), `:` (`Vec::<...>`), `.` (`Collections.<...>of`),
    // or another `<` / `(` / `,`. A comparison like `a < b` also has an identifier before `<`;
    // the inner scan below rejects `a < b, c` because there is no matching `>` before
    // `,` / `)` / `;` / operators.
    if prev.is_some_and(|ch| {
        !is_ident_char(ch as char) && !matches!(ch, b':' | b'.' | b'<' | b'(' | b',')
    }) {
        return None;
    }

    let mut depth = 1usize;
    let mut i = start + 1;
    let scan_limit = (start + 512).min(bytes.len());
    while i < scan_limit {
        let b = bytes[i];
        match b {
            b'<' => {
                if matches!(bytes.get(i + 1), Some(b'=' | b'<')) {
                    return None;
                }
                depth += 1;
            }
            b'>' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    return None;
                }
                depth -= 1;
                if depth == 0 {
                    // Verify the token right after `>` looks like a type usage (`()`, `)`, `,`,
                    // `.`, `[`, `::`, identifier, or end-of-slice) rather than a binary expr.
                    let after = bytes[i + 1..]
                        .iter()
                        .position(|c| !c.is_ascii_whitespace())
                        .map(|off| bytes[i + 1 + off]);
                    let valid_after = after.is_none_or(|c| {
                        is_ident_char(c as char)
                            || matches!(c, b'(' | b')' | b',' | b'.' | b'[' | b':' | b'>' | b';')
                    });
                    return valid_after.then_some(i);
                }
            }
            b'(' | b')' | b'{' | b'}' | b';' | b'"' | b'=' | b'!' | b'|' | b'+' | b'*' | b'/'
            | b'%' | b'^' | b'~' | b'\n' => {
                return None;
            }
            b'&' if bytes.get(i + 1) == Some(&b'&') => return None,
            b'-' if bytes.get(i + 1) == Some(&b'>') => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_matching_close_paren(text: &str, open_rel: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = open_rel + 1;
    let mut depth = 1usize;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut in_double = false;
    let mut in_single = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_double = true;
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b';' if depth == 1 => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

const CONTROL_FLOW_PARENS: &[&str] = &[
    "if",
    "else",
    "for",
    "while",
    "do",
    "switch",
    "case",
    "catch",
    "finally",
    "try",
    "synchronized",
    "return",
    "throw",
    "assert",
    "yield",
    "sizeof",
    "typeof",
    "when",
    "match",
    "loop",
    "unsafe",
    "async",
    "super",
    "this",
];

const NON_TYPE_PREDECESSOR_WORDS: &[&str] = &[
    "return", "throw", "yield", "case", "else", "in", "await", "new", "assert",
];

const DECL_KEYWORDS: &[&str] = &[
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "synchronized",
    "native",
    "default",
    "override",
    "open",
    "suspend",
    "inline",
    "fn",
    "fun",
    "record",
    "class",
    "interface",
    "enum",
    "struct",
];

fn parse_call_target_before_paren(
    before_open: &str,
    lang: SourceLanguageKind,
) -> Option<(String, Option<String>, bool)> {
    let bytes = before_open.as_bytes();
    let mut idx = bytes.len();
    while idx > 0 && bytes[idx - 1].is_ascii_whitespace() {
        idx -= 1;
    }
    // Skip balanced `<...>` type arguments: `new ArrayList<String>(` or `Vec::<i32>::new(`.
    if idx > 0 && bytes[idx - 1] == b'>' {
        let mut depth = 0usize;
        let mut j = idx;
        while j > 0 {
            j -= 1;
            if bytes[j] == b'>' {
                depth += 1;
            } else if bytes[j] == b'<' {
                depth -= 1;
                if depth == 0 {
                    idx = j;
                    break;
                }
            } else if matches!(bytes[j], b';' | b'{' | b'}' | b'(' | b')') {
                return None;
            }
        }
        while idx > 0 && bytes[idx - 1].is_ascii_whitespace() {
            idx -= 1;
        }
        if idx >= 2 && &bytes[idx - 2..idx] == b"::" {
            idx -= 2;
            while idx > 0 && bytes[idx - 1].is_ascii_whitespace() {
                idx -= 1;
            }
        }
    }

    let name_end = idx;
    while idx > 0 && is_ident_char(bytes[idx - 1] as char) {
        idx -= 1;
    }
    let call_name = before_open[idx..name_end].to_owned();
    let first_ch = call_name.chars().next()?;
    if !is_ident_start(first_ch) || CONTROL_FLOW_PARENS.contains(&call_name.as_str()) {
        return None;
    }

    let before_name = before_open[..idx].trim_end();
    if let Some(before_dot) = before_name.strip_suffix("::") {
        if before_dot.ends_with(':') {
            return None;
        }
        let (qualifier, _) = extract_receiver_expression(before_dot);
        return Some((call_name, qualifier, false));
    }
    if let Some(before_dot) = before_name.strip_suffix('.') {
        if before_dot.ends_with('.') {
            return None;
        }
        // Check `new java.util.ArrayList(` vs `obj.method(`.
        let (qualifier, _) = extract_receiver_expression(before_dot);
        let is_ctor = has_leading_new_keyword(before_dot, qualifier.as_deref());
        return Some((call_name, qualifier, is_ctor));
    }

    // Check `new Type(`.
    if let Some(before_new) = before_name.strip_suffix("new")
        && before_new
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c))
    {
        return Some((call_name, None, true));
    }

    // Reject method/function declarations (`public void foo(int a)`, `fun foo(a: Int)`, `fn foo(`).
    if looks_like_callable_declaration(before_name, lang) {
        return None;
    }

    Some((call_name, None, false))
}

fn has_leading_new_keyword(before_dot: &str, qualifier: Option<&str>) -> bool {
    let Some(qual) = qualifier else {
        return false;
    };
    let trimmed = before_dot.trim_end();
    let Some(prefix) = trimmed.strip_suffix(qual) else {
        return false;
    };
    let prefix_trimmed = prefix.trim_end();
    prefix_trimmed
        .strip_suffix("new")
        .is_some_and(|before_new| {
            before_new
                .chars()
                .next_back()
                .is_none_or(|c| !is_ident_char(c))
        })
}

fn looks_like_callable_declaration(before_name: &str, lang: SourceLanguageKind) -> bool {
    if before_name.is_empty() {
        return false;
    }
    let last_byte = before_name.as_bytes()[before_name.len() - 1];
    // Statements/expressions: `= foo(`, `, foo(`, `(foo(`, `; foo(`, `{ foo(`, `: foo(`, etc.
    if matches!(
        last_byte,
        b'=' | b','
            | b'('
            | b'['
            | b';'
            | b'{'
            | b'}'
            | b':'
            | b'?'
            | b'!'
            | b'+'
            | b'-'
            | b'*'
            | b'/'
            | b'%'
            | b'&'
            | b'|'
            | b'^'
            | b'<'
    ) {
        return false;
    }
    if last_byte == b'>' {
        // `-> foo(` or `=> foo(` is an expression/lambda; `List<String> foo(` is a declaration.
        if before_name.ends_with("->") || before_name.ends_with("=>") {
            return false;
        }
        return lang == SourceLanguageKind::Java;
    }
    if last_byte == b']' {
        // `int[] foo(` in Java is a declaration; `arr[0]` cannot directly precede `foo(`.
        return lang == SourceLanguageKind::Java;
    }

    let last_word_start = before_name
        .rfind(|c: char| !is_ident_char(c))
        .map_or(0, |pos| pos + 1);
    let last_word = &before_name[last_word_start..];
    if DECL_KEYWORDS.contains(&last_word) {
        return true;
    }
    if lang == SourceLanguageKind::Java
        && !last_word.is_empty()
        && !NON_TYPE_PREDECESSOR_WORDS.contains(&last_word)
    {
        return true;
    }
    false
}

/// Resolves overload signatures for `ctx` using only `source_text`, `open_buffers`,
/// `workspace_files`, and the built-in JDK fallback catalog (`< 15 ms`, zero `jdt.ls`).
#[must_use]
pub fn resolve_local_parameter_info(
    ctx: &CallSiteContext,
    source_text: &str,
    open_buffers: &[(PathBuf, String)],
    project_root: Option<&Path>,
    workspace_files: &[PathBuf],
) -> Vec<ParameterInfoSignature> {
    resolve_local_parameter_info_with_options(
        ctx,
        source_text,
        open_buffers,
        project_root,
        workspace_files,
        true,
        None,
    )
}

/// Same as [`resolve_local_parameter_info`], allowing `kova_app` to disable `jdk_fallback` when
/// real `.jmod` archives are loaded and supply a field-type resolver callback.
#[must_use]
pub fn resolve_local_parameter_info_with_options(
    ctx: &CallSiteContext,
    source_text: &str,
    open_buffers: &[(PathBuf, String)],
    project_root: Option<&Path>,
    workspace_files: &[PathBuf],
    include_jdk_fallback: bool,
    jdk_field_resolver: Option<crate::completion::resolver::JdkFieldResolver<'_>>,
) -> Vec<ParameterInfoSignature> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if ctx.is_constructor {
        collect_workspace_constructors(
            ctx,
            source_text,
            open_buffers,
            project_root,
            workspace_files,
            &mut seen,
            &mut out,
        );
        return out;
    }

    if let Some(qualifier) = ctx.qualifier.as_deref() {
        resolve_qualified_local_parameter_info(
            ctx,
            qualifier,
            source_text,
            open_buffers,
            project_root,
            workspace_files,
            include_jdk_fallback,
            jdk_field_resolver,
            &mut seen,
            &mut out,
        );
        return out;
    }

    resolve_unqualified_local_parameter_info(
        ctx,
        source_text,
        open_buffers,
        project_root,
        workspace_files,
        include_jdk_fallback,
        &mut seen,
        &mut out,
    );

    out
}

#[allow(
    clippy::too_many_arguments,
    reason = "resolves qualified calls via local completion and multi-line workspace scan"
)]
fn resolve_qualified_local_parameter_info(
    ctx: &CallSiteContext,
    qualifier: &str,
    source_text: &str,
    open_buffers: &[(PathBuf, String)],
    project_root: Option<&Path>,
    workspace_files: &[PathBuf],
    include_jdk_fallback: bool,
    jdk_field_resolver: Option<crate::completion::resolver::JdkFieldResolver<'_>>,
    seen: &mut HashSet<String>,
    out: &mut Vec<ParameterInfoSignature>,
) {
    let comp_ctx = completion_context_for_qualifier(ctx, qualifier);
    let local = resolve_local_completion_with_options(
        &comp_ctx,
        source_text,
        open_buffers,
        project_root,
        workspace_files,
        include_jdk_fallback,
        jdk_field_resolver,
    );
    for proposal in local.proposals {
        if proposal.label == ctx.call_name && proposal.is_callable {
            let sig_text = proposal.params_signature.as_deref().unwrap_or("()");
            push_unique_sig(
                parse_signature_params_with_flags(sig_text, proposal.is_deprecated),
                seen,
                out,
            );
        }
    }
    // Also run multi-line workspace/local scan when the target is a local or project type,
    // because single-line completion scanning skips multi-line signatures.
    match local.receiver_target {
        Some(ReceiverTarget::CurrentType { .. }) => {
            collect_callables_in_text(
                source_text,
                None,
                &ctx.call_name,
                false,
                ctx.language,
                seen,
                out,
            );
        }
        Some(ReceiverTarget::ProjectType { type_name, .. }) => {
            collect_type_callables_across_workspace(
                ctx,
                &type_name,
                &ctx.call_name,
                false,
                source_text,
                open_buffers,
                project_root,
                workspace_files,
                seen,
                out,
            );
        }
        _ => {}
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "resolves unqualified calls from current file, Kotlin constructors, and static imports"
)]
fn resolve_unqualified_local_parameter_info(
    ctx: &CallSiteContext,
    source_text: &str,
    open_buffers: &[(PathBuf, String)],
    project_root: Option<&Path>,
    workspace_files: &[PathBuf],
    include_jdk_fallback: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<ParameterInfoSignature>,
) {
    // 1. Same file (enclosing class or top-level functions).
    collect_callables_in_text(
        source_text,
        None,
        &ctx.call_name,
        false,
        ctx.language,
        seen,
        out,
    );

    // 2. Kotlin constructor call without `new` (`User(...)`).
    if ctx.language == SourceLanguageKind::Kotlin
        && ctx
            .call_name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
    {
        collect_type_callables_across_workspace(
            ctx,
            &ctx.call_name,
            &ctx.call_name,
            true,
            source_text,
            open_buffers,
            project_root,
            workspace_files,
            seen,
            out,
        );
    }

    // 3. Static imports (`import static java.util.Objects.requireNonNull;`, `import static pkg.Util.*;`).
    for imp in &ctx.imports {
        if !imp.is_static {
            continue;
        }
        let owner_fqcn = if imp.symbol.as_deref() == Some(ctx.call_name.as_str()) {
            imp.path.rsplit_once('.').map(|(owner, _)| owner.to_owned())
        } else if imp.is_wildcard {
            Some(imp.path.trim_end_matches(".*").to_owned())
        } else {
            None
        };
        let Some(owner) = owner_fqcn else {
            continue;
        };
        if include_jdk_fallback {
            for prop in lookup_jdk_fallback(&owner, true, false) {
                if prop.label == ctx.call_name && prop.is_callable {
                    let sig_text = prop.params_signature.as_deref().unwrap_or("()");
                    push_unique_sig(
                        parse_signature_params_with_flags(sig_text, prop.is_deprecated),
                        seen,
                        out,
                    );
                }
            }
        }
        let simple = owner.rsplit('.').next().unwrap_or(&owner);
        collect_type_callables_across_workspace(
            ctx,
            simple,
            &ctx.call_name,
            false,
            source_text,
            open_buffers,
            project_root,
            workspace_files,
            seen,
            out,
        );
    }

    // 4. Imported Rust/Kotlin top-level functions across open buffers and workspace files.
    if matches!(
        ctx.language,
        SourceLanguageKind::Kotlin | SourceLanguageKind::Rust
    ) {
        let imported = ctx
            .imports
            .iter()
            .any(|imp| imp.local_name() == Some(ctx.call_name.as_str()) || imp.is_wildcard);
        if imported {
            for (path, text) in open_buffers {
                if ctx.language.matches_path(path) {
                    collect_callables_in_text(
                        text,
                        None,
                        &ctx.call_name,
                        false,
                        ctx.language,
                        seen,
                        out,
                    );
                }
            }
        }
    }
}

/// Builds a [`CompletionContext`] suitable for resolving `ctx.qualifier` via
/// [`resolve_receiver_target`].
#[must_use]
pub fn completion_context_for_qualifier(
    ctx: &CallSiteContext,
    qualifier: &str,
) -> CompletionContext {
    let (receiver, receiver_chain) = extract_receiver_expression(qualifier);
    let receiver_chain = if receiver_chain.is_empty() {
        qualifier
            .split(['.', ':'])
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        receiver_chain
    };
    let separator = if qualifier.contains("::") && ctx.language == SourceLanguageKind::Rust {
        Some(CompletionSeparator::DoubleColon)
    } else {
        Some(CompletionSeparator::Dot)
    };
    CompletionContext {
        language: ctx.language,
        trigger_kind: CompletionTriggerKind::Invoked,
        receiver: receiver.or_else(|| Some(qualifier.to_owned())),
        receiver_chain,
        separator,
        is_method_reference: false,
        prefix: String::new(),
        anchor_byte: ctx.open_paren_byte,
        replace_range: ctx.open_paren_byte..ctx.open_paren_byte,
        package_name: ctx.package_name.clone(),
        imports: ctx.imports.clone(),
    }
}

/// Resolves the [`ReceiverTarget`] for a qualified [`CallSiteContext`].
#[must_use]
pub fn resolve_call_receiver_target(
    ctx: &CallSiteContext,
    source_text: &str,
    open_buffers: &[(PathBuf, String)],
    project_root: Option<&Path>,
    workspace_files: &[PathBuf],
) -> Option<ReceiverTarget> {
    let qualifier = ctx.qualifier.as_deref()?;
    let comp_ctx = completion_context_for_qualifier(ctx, qualifier);
    Some(resolve_receiver_target(
        &comp_ctx,
        source_text,
        open_buffers,
        project_root,
        workspace_files,
    ))
}

fn push_unique_sig(
    sig: ParameterInfoSignature,
    seen: &mut HashSet<String>,
    out: &mut Vec<ParameterInfoSignature>,
) {
    if seen.insert(sig.display.clone()) {
        out.push(sig);
    }
}

fn collect_workspace_constructors(
    ctx: &CallSiteContext,
    source_text: &str,
    open_buffers: &[(PathBuf, String)],
    project_root: Option<&Path>,
    workspace_files: &[PathBuf],
    seen: &mut HashSet<String>,
    out: &mut Vec<ParameterInfoSignature>,
) {
    collect_type_callables_across_workspace(
        ctx,
        &ctx.call_name,
        &ctx.call_name,
        true,
        source_text,
        open_buffers,
        project_root,
        workspace_files,
        seen,
        out,
    );
}

#[allow(
    clippy::too_many_arguments,
    reason = "scans source, open buffers, and prioritized workspace files within time budget"
)]
fn collect_type_callables_across_workspace(
    ctx: &CallSiteContext,
    type_name: &str,
    call_name: &str,
    is_constructor: bool,
    source_text: &str,
    open_buffers: &[(PathBuf, String)],
    project_root: Option<&Path>,
    workspace_files: &[PathBuf],
    seen: &mut HashSet<String>,
    out: &mut Vec<ParameterInfoSignature>,
) {
    collect_callables_in_text(
        source_text,
        Some(type_name),
        call_name,
        is_constructor,
        ctx.language,
        seen,
        out,
    );

    let open_set: HashSet<&Path> = open_buffers.iter().map(|(p, _)| p.as_path()).collect();
    for (path, text) in open_buffers {
        if ctx.language.matches_path(path) {
            let lang = effective_lang(path, ctx.language);
            collect_callables_in_text(
                text,
                Some(type_name),
                call_name,
                is_constructor,
                lang,
                seen,
                out,
            );
        }
    }

    let started = Instant::now();
    for path in prioritized_paths(type_name, ctx, workspace_files) {
        if started.elapsed() > LEVEL1_SCAN_BUDGET {
            break;
        }
        if open_set.contains(path.as_path()) {
            continue;
        }
        let disk = match project_root {
            Some(root) if path.is_relative() => root.join(&path),
            _ => path.clone(),
        };
        let Ok(text) = std::fs::read_to_string(&disk) else {
            continue;
        };
        let lang = effective_lang(&path, ctx.language);
        collect_callables_in_text(
            &text,
            Some(type_name),
            call_name,
            is_constructor,
            lang,
            seen,
            out,
        );
    }
}

fn effective_lang(path: &Path, fallback: SourceLanguageKind) -> SourceLanguageKind {
    let detected = SourceLanguageKind::from_path(path);
    if detected == SourceLanguageKind::Unknown {
        fallback
    } else {
        detected
    }
}

fn prioritized_paths(
    type_name: &str,
    ctx: &CallSiteContext,
    workspace_files: &[PathBuf],
) -> Vec<PathBuf> {
    let mut tier1 = Vec::new();
    let mut tier2 = Vec::new();
    let mut tier3 = Vec::new();
    for path in workspace_files {
        if is_ignored_path(path) || !ctx.language.matches_path(path) {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if stem == type_name {
            tier1.push(path.clone());
        } else if ctx.imports.iter().any(|imp| {
            imp.local_name() == Some(type_name) && path.to_string_lossy().contains(type_name)
        }) {
            tier2.push(path.clone());
        } else {
            tier3.push(path.clone());
        }
    }
    tier1.into_iter().chain(tier2).chain(tier3).collect()
}

/// Extracts overloaded method or constructor signatures for `call_name` from `text`,
/// handling both single-line and multi-line declarations as well as Java records and Kotlin
/// primary constructors.
fn collect_callables_in_text(
    text: &str,
    target_type: Option<&str>,
    call_name: &str,
    is_constructor: bool,
    lang: SourceLanguageKind,
    seen: &mut HashSet<String>,
    out: &mut Vec<ParameterInfoSignature>,
) {
    if !text.contains(call_name) {
        return;
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut inside_target = target_type.is_none();
    let mut block_depth: isize = 0;
    let mut type_matched_found_explicit_ctor = false;
    let mut saw_target_type_header = false;
    let mut next_is_deprecated = false;

    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            idx += 1;
            continue;
        }

        if let Some(ty_name) = target_type
            && !inside_target
        {
            let matched = match lang {
                SourceLanguageKind::Java | SourceLanguageKind::Kotlin => [
                    "class ",
                    "interface ",
                    "enum ",
                    "record ",
                    "object ",
                    "enum class ",
                    "data class ",
                    "sealed class ",
                ]
                .iter()
                .any(|kw| find_keyword_decl_in_line(line, kw, ty_name).is_some()),
                SourceLanguageKind::Rust => ["struct ", "enum ", "trait "]
                    .iter()
                    .any(|kw| find_keyword_decl_in_line(line, kw, ty_name).is_some()),
                SourceLanguageKind::Sql | SourceLanguageKind::Unknown => false,
            };
            if matched {
                saw_target_type_header = true;
                if is_constructor {
                    if lang == SourceLanguageKind::Java
                        && find_keyword_decl_in_line(line, "record ", ty_name).is_some()
                        && let Some(params) = extract_paren_group_from_lines(&lines, idx, ty_name)
                    {
                        type_matched_found_explicit_ctor = true;
                        push_unique_sig(
                            parse_signature_params_with_flags(&params, next_is_deprecated),
                            seen,
                            out,
                        );
                    } else if lang == SourceLanguageKind::Kotlin
                        && let Some(params) = extract_paren_group_from_lines(&lines, idx, ty_name)
                    {
                        type_matched_found_explicit_ctor = true;
                        push_unique_sig(
                            parse_signature_params_with_flags(
                                &clean_kotlin_ctor_params(&params),
                                next_is_deprecated,
                            ),
                            seen,
                            out,
                        );
                    }
                }
                let (opens, closes) = count_braces(line);
                if opens > closes {
                    inside_target = true;
                    block_depth = opens - closes;
                }
            }
            next_is_deprecated = false;
            idx += 1;
            continue;
        }

        if trimmed.starts_with("@Deprecated") || trimmed.starts_with("#[deprecated") {
            next_is_deprecated = true;
            idx += 1;
            continue;
        }
        if trimmed.starts_with('@') || trimmed.starts_with("#[") {
            idx += 1;
            continue;
        }

        let at_member_level = target_type.is_none() || block_depth == 1;
        if at_member_level {
            let deprecated = std::mem::take(&mut next_is_deprecated);
            if let Some(params) =
                match_callable_signature_at_line(&lines, idx, call_name, is_constructor, lang)
            {
                if is_constructor {
                    type_matched_found_explicit_ctor = true;
                }
                push_unique_sig(
                    parse_signature_params_with_flags(&params, deprecated),
                    seen,
                    out,
                );
            }
        } else {
            next_is_deprecated = false;
        }

        if target_type.is_some() {
            let (opens, closes) = count_braces(line);
            block_depth += opens - closes;
            if block_depth <= 0 {
                inside_target = false;
                block_depth = 0;
            }
        }
        idx += 1;
    }

    if is_constructor
        && saw_target_type_header
        && !type_matched_found_explicit_ctor
        && out.is_empty()
    {
        push_unique_sig(parse_signature_params("()"), seen, out);
    }
}

fn match_callable_signature_at_line(
    lines: &[&str],
    start_idx: usize,
    call_name: &str,
    is_constructor: bool,
    lang: SourceLanguageKind,
) -> Option<String> {
    let line = lines[start_idx].trim();
    if line.starts_with("return ") || line.starts_with("throw ") || !line.contains(call_name) {
        return None;
    }
    match lang {
        SourceLanguageKind::Java => {
            if find_keyword_decl_in_line(line, "class ", call_name).is_some()
                || find_keyword_decl_in_line(line, "interface ", call_name).is_some()
                || find_keyword_decl_in_line(line, "enum ", call_name).is_some()
                || find_keyword_decl_in_line(line, "record ", call_name).is_some()
            {
                return None;
            }
            let pos = find_ident_followed_by_open_paren(line, call_name)?;
            let before = line[..pos].trim();
            if before.ends_with('.') || before.ends_with("new") || before.ends_with('=') {
                return None;
            }
            let is_ctor_decl = before.is_empty()
                || before
                    .split_whitespace()
                    .all(|w| matches!(w, "public" | "protected" | "private"));
            if is_constructor && !is_ctor_decl {
                return None;
            }
            if !is_constructor && is_ctor_decl {
                return None;
            }
            // Reject call statements ending with `;` (e.g. `foo(1, 2);` inside a body) unless
            // it's an abstract/interface declaration starting with a return type or modifiers.
            let params = extract_paren_group_from_lines(lines, start_idx, call_name)?;
            if !is_constructor && before.is_empty() {
                return None;
            }
            Some(params)
        }
        SourceLanguageKind::Kotlin => {
            if is_constructor {
                if let Some(pos) = find_keyword_decl_in_line(line, "constructor", "")
                    && line[pos..].trim_start().starts_with('(')
                {
                    return extract_paren_group_from_lines(lines, start_idx, "constructor");
                }
                return None;
            }
            let _ = find_keyword_decl_in_line(line, "fun ", call_name)?;
            extract_paren_group_from_lines(lines, start_idx, call_name)
        }
        SourceLanguageKind::Rust => {
            if is_constructor {
                return None;
            }
            let _ = find_keyword_decl_in_line(line, "fn ", call_name)?;
            let params = extract_paren_group_from_lines(lines, start_idx, call_name)?;
            Some(strip_rust_self_from_params(&params))
        }
        SourceLanguageKind::Sql | SourceLanguageKind::Unknown => None,
    }
}

fn find_ident_followed_by_open_paren(line: &str, name: &str) -> Option<usize> {
    let mut offset = 0usize;
    while let Some(rel) = line[offset..].find(name) {
        let start = offset + rel;
        let end = start + name.len();
        let before_ok = line[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let after = line[end..].trim_start();
        if before_ok && after.starts_with('(') {
            return Some(start);
        }
        offset = end;
    }
    None
}

fn extract_paren_group_from_lines(
    lines: &[&str],
    start_idx: usize,
    anchor_name: &str,
) -> Option<String> {
    let mut joined = String::new();
    let end_idx = (start_idx + 12).min(lines.len());
    for raw in &lines[start_idx..end_idx] {
        let t = raw.trim();
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(t);
        if let Some(pos) = find_ident_followed_by_open_paren(&joined, anchor_name)
            && let Some(open_rel) = joined[pos + anchor_name.len()..].find('(')
        {
            let open = pos + anchor_name.len() + open_rel;
            if let Some(close) = find_matching_close_paren(&joined, open) {
                return Some(joined[open..=close].to_owned());
            }
        }
    }
    None
}

fn clean_kotlin_ctor_params(params: &str) -> String {
    let trimmed = params.trim();
    let inner = trimmed
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(trimmed);
    let cleaned: Vec<String> = split_top_level_commas(inner)
        .into_iter()
        .map(|part| {
            let p = part.trim();
            let mut rest = p;
            for kw in [
                "private ",
                "protected ",
                "internal ",
                "public ",
                "val ",
                "var ",
            ] {
                if let Some(stripped) = rest.strip_prefix(kw) {
                    rest = stripped.trim_start();
                }
            }
            rest.to_owned()
        })
        .collect();
    format!("({})", cleaned.join(", "))
}

fn strip_rust_self_from_params(params: &str) -> String {
    let trimmed = params.trim();
    let inner = trimmed
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(trimmed);
    let filtered: Vec<&str> = split_top_level_commas(inner)
        .into_iter()
        .map(str::trim)
        .filter(|p| {
            let first = p.split([':', ' ']).next().unwrap_or("").trim();
            !matches!(first, "self" | "&self" | "&mut")
                && !p.starts_with("&mut self")
                && !p.starts_with("mut self")
        })
        .collect();
    format!("({})", filtered.join(", "))
}

fn is_varargs_param(label: &str) -> bool {
    label.contains("...") || label.starts_with("vararg ") || label.contains(" vararg ")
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

#[cfg(test)]
mod tests {
    use kova_buffer::Buffer;

    use super::*;

    #[test]
    fn extract_call_site_counts_top_level_commas_and_tracks_nested_calls() {
        let src = "class Demo { void m() { Objects.compare(a, foo(x, y), z); } }";
        let buf = Buffer::from_text(src);
        let snap = buf.snapshot();
        let path = Path::new("src/Demo.java");

        // Caret right after `Objects.compare(a, foo(x, y), ` -> param index 2 of `compare`.
        let caret_outer = src.find(", z)").unwrap_or(0) + 2;
        let outer = extract_call_site(&snap, path, caret_outer);
        assert!(outer.is_some());
        if let Some(ctx) = outer {
            assert_eq!(ctx.call_name, "compare");
            assert_eq!(ctx.qualifier.as_deref(), Some("Objects"));
            assert!(!ctx.is_constructor);
            assert_eq!(ctx.active_param_index, 2);
            assert_eq!(src.as_bytes()[ctx.open_paren_byte], b'(');
            assert_eq!(ctx.close_paren_byte.map(|i| src.as_bytes()[i]), Some(b')'));
        }

        // Caret inside `foo(x, |y)` -> innermost call is `foo`, param index 1.
        let caret_inner = src.find("y)").unwrap_or(0);
        let inner = extract_call_site(&snap, path, caret_inner);
        assert!(inner.is_some());
        if let Some(ctx) = inner {
            assert_eq!(ctx.call_name, "foo");
            assert_eq!(ctx.qualifier, None);
            assert_eq!(ctx.active_param_index, 1);
        }
    }

    #[test]
    fn extract_call_site_handles_generics_vs_comparison_operators_and_strings() {
        let path = Path::new("src/Demo.java");

        // Generic type arguments with commas inside `<String, List<Integer>>` must NOT count as param commas.
        let gen_src = "class Demo { void m() { foo(new HashMap<String, List<Integer>>(), \"a, b\", 'x', /* c, d */ ); } }";
        let gen_buf = Buffer::from_text(gen_src);
        let caret = gen_src.find("); }").unwrap_or(0);
        let ctx = extract_call_site(&gen_buf.snapshot(), path, caret);
        assert_eq!(ctx.as_ref().map(|c| c.call_name.as_str()), Some("foo"));
        assert_eq!(ctx.as_ref().map(|c| c.active_param_index), Some(3));

        // Comparison operator `<` (`a < b, c`) must NOT suppress comma counting!
        let cmp_src = "class Demo { void m(int a, int b, int c) { foo(a < b, c); } }";
        let cmp_buf = Buffer::from_text(cmp_src);
        let cmp_caret = cmp_src.find("c);").unwrap_or(0);
        let cmp_ctx = extract_call_site(&cmp_buf.snapshot(), path, cmp_caret);
        assert_eq!(cmp_ctx.as_ref().map(|c| c.call_name.as_str()), Some("foo"));
        assert_eq!(cmp_ctx.as_ref().map(|c| c.active_param_index), Some(1));

        // `a < b && c > d, e` must also count the comma.
        let logic_src =
            "class Demo { void m(int a, int b, int c, int d) { foo(a < b && c > d, 1); } }";
        let logic_buf = Buffer::from_text(logic_src);
        let logic_caret = logic_src.find("1);").unwrap_or(0);
        let logic_ctx = extract_call_site(&logic_buf.snapshot(), path, logic_caret);
        assert_eq!(logic_ctx.as_ref().map(|c| c.active_param_index), Some(1));
    }

    #[test]
    fn extract_call_site_rejects_comments_strings_control_flow_and_declarations() {
        let path = Path::new("src/Demo.java");

        let comment_src = "class Demo { // foo(a, b)\n }";
        let c_buf = Buffer::from_text(comment_src);
        assert!(
            extract_call_site(&c_buf.snapshot(), path, comment_src.find("b)").unwrap_or(0))
                .is_none()
        );

        let str_src = "class Demo { String s = \"foo(a, b)\"; }";
        let s_buf = Buffer::from_text(str_src);
        assert!(
            extract_call_site(&s_buf.snapshot(), path, str_src.find("b)").unwrap_or(0)).is_none()
        );

        let if_src = "class Demo { void m() { if (a && b) {} } }";
        let i_buf = Buffer::from_text(if_src);
        assert!(
            extract_call_site(&i_buf.snapshot(), path, if_src.find("b)").unwrap_or(0)).is_none()
        );

        let decl_src = "class Demo { public void foo(int a, int b) {} }";
        let d_buf = Buffer::from_text(decl_src);
        assert!(
            extract_call_site(&d_buf.snapshot(), path, decl_src.find("int b").unwrap_or(0))
                .is_none()
        );
    }

    #[test]
    fn parse_signature_params_computes_exact_ranges_varargs_and_empty() {
        let sig = parse_signature_params("(T a, T b, Comparator<? super T> c)");
        assert_eq!(sig.display, "T a, T b, Comparator<? super T> c");
        assert!(!sig.is_varargs);
        assert_eq!(sig.params.len(), 3);
        assert_eq!(&sig.display[sig.params[0].range.clone()], "T a");
        assert_eq!(&sig.display[sig.params[1].range.clone()], "T b");
        assert_eq!(
            &sig.display[sig.params[2].range.clone()],
            "Comparator<? super T> c"
        );

        let varargs = parse_signature_params("(String fmt, Object... args)");
        assert!(varargs.is_varargs);
        assert_eq!(varargs.params.len(), 2);
        assert_eq!(
            &varargs.display[varargs.params[1].range.clone()],
            "Object... args"
        );

        let empty = parse_signature_params("()");
        assert_eq!(empty.display, NO_PARAMETERS_LABEL);
        assert_eq!(empty.params.len(), 0);
        assert!(!empty.is_varargs);
    }

    #[test]
    fn resolve_local_parameter_info_handles_jdk_fallback_and_workspace_overloads() {
        let src = "\
package demo;
import java.util.Objects;
public class Demo {
    void test() {
        Objects.compare(a, );
    }
}
";
        let buf = Buffer::from_text(src);
        let path = Path::new("src/Demo.java");
        let caret = src.find(");").unwrap_or(0);
        let ctx = extract_call_site(&buf.snapshot(), path, caret);
        assert!(ctx.is_some());
        if let Some(ctx) = ctx {
            assert_eq!(ctx.active_param_index, 1);
            let sigs = resolve_local_parameter_info(&ctx, src, &[], None, &[]);
            assert_eq!(sigs.len(), 1);
            assert_eq!(sigs[0].display, "T a, T b, Comparator<? super T> c");
        }

        // Same-file overloaded method with multi-line signature + `@Deprecated`.
        let local_src = "\
package demo;
public class OrderService {
    public void submit(String id) {}
    @Deprecated
    public void submit(
        String id,
        int qty
    ) {}
    void run() {
        submit(\"A1\", );
    }
}
";
        let local_buf = Buffer::from_text(local_src);
        let local_caret = local_src.find(");").unwrap_or(0);
        let local_ctx = extract_call_site(&local_buf.snapshot(), path, local_caret);
        assert!(local_ctx.is_some());
        if let Some(ctx) = local_ctx {
            let sigs = resolve_local_parameter_info(&ctx, local_src, &[], None, &[]);
            assert_eq!(sigs.len(), 2);
            assert_eq!(sigs[0].display, "String id");
            assert!(!sigs[0].is_deprecated);
            assert_eq!(sigs[1].display, "String id, int qty");
            assert!(sigs[1].is_deprecated);
        }

        // Constructor call across open buffers.
        let caller_src = "class Caller { void m() { new Pair(\"x\", ); } }";
        let pair_src = "public record Pair(String left, int right) {}";
        let caller_buf = Buffer::from_text(caller_src);
        let ctor_caret = caller_src.find(");").unwrap_or(0);
        let ctor_ctx = extract_call_site(&caller_buf.snapshot(), path, ctor_caret);
        assert!(ctor_ctx.is_some());
        if let Some(ctx) = ctor_ctx {
            assert!(ctx.is_constructor);
            let sigs = resolve_local_parameter_info(
                &ctx,
                caller_src,
                &[(PathBuf::from("src/Pair.java"), pair_src.to_owned())],
                None,
                &[],
            );
            assert_eq!(sigs.len(), 1);
            assert_eq!(sigs[0].display, "String left, int right");
        }
    }
}
