//! Headless local refactoring engine behind *Refactor This...* and the `IntelliJ` refactoring
//! shortcuts (`KOVA-084`).
//!
//! The engine is purely lexical: it never waits for `jdt.ls` or any other language server, so
//! every refactoring is available the moment a Java or Kotlin file is opened. It understands
//! enough structure (string / comment masking, brace matching, class and method bodies, local
//! declarations) to plan:
//!
//! - *Introduce Variable* ([`RefactorKind::IntroduceVariable`]),
//! - *Introduce Constant* ([`RefactorKind::IntroduceConstant`]),
//! - *Introduce Field* ([`RefactorKind::IntroduceField`]),
//! - *Extract Method* ([`RefactorKind::ExtractMethod`]),
//! - *Inline Variable* ([`RefactorKind::Inline`]).
//!
//! Every plan is a list of non-overlapping [`TextEdit`]s in pre-edit coordinates that the editor
//! applies as one compound Undo step, plus the post-edit selections (all occurrences of a newly
//! introduced name, ready for in-place renaming).

use std::fmt::{self, Write as _};
use std::ops::Range;

use kova_buffer::TextEdit;

use crate::builtin_actions::ids;
use crate::keymap::Platform;
use crate::navigation::SourceLanguageKind;

/// One refactoring offered by *Refactor This...* (`KOVA-084`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefactorKind {
    /// *Rename...* (`Shift+F6`): in-place rename of all occurrences.
    Rename,
    /// *Change Signature...* (not available in the local engine yet).
    ChangeSignature,
    /// *Introduce Variable...* (`Cmd+Alt+V` / `Ctrl+Alt+V`).
    IntroduceVariable,
    /// *Introduce Constant...* (`Cmd+Alt+C` / `Ctrl+Alt+C`).
    IntroduceConstant,
    /// *Introduce Field...* (`Cmd+Alt+F` / `Ctrl+Alt+F`).
    IntroduceField,
    /// *Extract Method...* (`Cmd+Alt+M` / `Ctrl+Alt+M`).
    ExtractMethod,
    /// *Inline...* (`Cmd+Alt+N` / `Ctrl+Alt+N`).
    Inline,
}

impl RefactorKind {
    /// Order of the entries in the *Refactor This...* popup (mirrors `IntelliJ`).
    pub const MENU_ORDER: [Self; 7] = [
        Self::Rename,
        Self::ChangeSignature,
        Self::IntroduceVariable,
        Self::IntroduceConstant,
        Self::IntroduceField,
        Self::ExtractMethod,
        Self::Inline,
    ];

    /// Popup label.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Rename => "Rename...",
            Self::ChangeSignature => "Change Signature...",
            Self::IntroduceVariable => "Introduce Variable...",
            Self::IntroduceConstant => "Introduce Constant...",
            Self::IntroduceField => "Introduce Field...",
            Self::ExtractMethod => "Extract Method...",
            Self::Inline => "Inline...",
        }
    }

    /// Canonical action id bound in the `JetBrains` keymap presets.
    #[must_use]
    pub const fn action_id(self) -> &'static str {
        match self {
            Self::Rename => ids::REFACTOR_RENAME,
            Self::ChangeSignature => ids::REFACTOR_CHANGE_SIGNATURE,
            Self::IntroduceVariable => ids::REFACTOR_EXTRACT_VARIABLE,
            Self::IntroduceConstant => ids::REFACTOR_EXTRACT_CONSTANT,
            Self::IntroduceField => ids::REFACTOR_EXTRACT_FIELD,
            Self::ExtractMethod => ids::REFACTOR_EXTRACT_METHOD,
            Self::Inline => ids::REFACTOR_INLINE,
        }
    }

    /// Default `JetBrains` shortcut shown on the right of the popup row.
    #[must_use]
    pub const fn shortcut_hint(self, platform: Platform) -> &'static str {
        match (self, platform) {
            (Self::Rename, _) => "Shift+F6",
            (Self::ChangeSignature, Platform::MacOs) => "Cmd+F6",
            (Self::ChangeSignature, Platform::Linux) => "Ctrl+F6",
            (Self::IntroduceVariable, Platform::MacOs) => "Cmd+Alt+V",
            (Self::IntroduceVariable, Platform::Linux) => "Ctrl+Alt+V",
            (Self::IntroduceConstant, Platform::MacOs) => "Cmd+Alt+C",
            (Self::IntroduceConstant, Platform::Linux) => "Ctrl+Alt+C",
            (Self::IntroduceField, Platform::MacOs) => "Cmd+Alt+F",
            (Self::IntroduceField, Platform::Linux) => "Ctrl+Alt+F",
            (Self::ExtractMethod, Platform::MacOs) => "Cmd+Alt+M",
            (Self::ExtractMethod, Platform::Linux) => "Ctrl+Alt+M",
            (Self::Inline, Platform::MacOs) => "Cmd+Alt+N",
            (Self::Inline, Platform::Linux) => "Ctrl+Alt+N",
        }
    }
}

/// Error explaining why a refactoring cannot be applied; the buffer stays untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefactorError {
    message: String,
}

impl RefactorError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Human readable reason shown in the status bar.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for RefactorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RefactorError {}

type RefactorResult<T> = Result<T, RefactorError>;

/// Input of [`plan_refactor`]: the whole document, the primary selection and the language.
#[derive(Debug, Clone)]
pub struct RefactorRequest<'a> {
    /// Full document text.
    pub text: &'a str,
    /// Primary selection as a byte range (empty = caret).
    pub selection: Range<usize>,
    /// Language of the document.
    pub language: SourceLanguageKind,
}

/// Result of [`plan_refactor`]: edits applied as one Undo step and the selections afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefactorPlan {
    /// Refactoring that produced this plan.
    pub kind: RefactorKind,
    /// Sorted, non-overlapping edits in pre-edit byte coordinates.
    pub edits: Vec<TextEdit>,
    /// Document text after applying [`Self::edits`].
    pub new_text: String,
    /// Selections in post-edit byte coordinates (first one is primary).
    pub selections: Vec<Range<usize>>,
    /// Short status message (`Introduced variable 'sum'`).
    pub summary: String,
}

/// One row of the *Refactor This...* popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefactorMenuItem {
    /// Refactoring triggered by the row.
    pub kind: RefactorKind,
    /// Row label.
    pub title: &'static str,
    /// Platform shortcut hint (`Cmd+Alt+V`).
    pub shortcut: &'static str,
    /// Why the row is disabled (`None` = enabled).
    pub disabled_reason: Option<String>,
}

impl RefactorMenuItem {
    /// Whether the refactoring can run at the current caret / selection.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.disabled_reason.is_none()
    }
}

/// Builds the *Refactor This...* rows for `request`, disabling the ones that cannot run.
#[must_use]
pub fn refactor_menu(request: &RefactorRequest<'_>, platform: Platform) -> Vec<RefactorMenuItem> {
    RefactorKind::MENU_ORDER
        .iter()
        .map(|&kind| {
            let disabled_reason = match kind {
                RefactorKind::Rename => identifier_at(request.text, request.selection.start)
                    .is_none()
                    .then(|| "No symbol at caret".to_owned()),
                RefactorKind::ChangeSignature => Some("Not available yet".to_owned()),
                _ => plan_refactor(kind, request).err().map(|e| e.message),
            };
            RefactorMenuItem {
                kind,
                title: kind.title(),
                shortcut: kind.shortcut_hint(platform),
                disabled_reason,
            }
        })
        .collect()
}

/// Plans `kind` at `request` without touching any buffer.
///
/// # Errors
///
/// Returns [`RefactorError`] when the language is unsupported, the caret / selection does not
/// fit the refactoring, or the result would not compile (unknown types, modified locals,
/// `return` inside an extracted block, ...).
pub fn plan_refactor(
    kind: RefactorKind,
    request: &RefactorRequest<'_>,
) -> RefactorResult<RefactorPlan> {
    let lang = match request.language {
        SourceLanguageKind::Java => Lang::Java,
        SourceLanguageKind::Kotlin => Lang::Kotlin,
        _ => {
            return Err(RefactorError::new(
                "Refactoring is available for Java and Kotlin files",
            ));
        }
    };
    let len = request.text.len();
    let start = request.selection.start.min(len);
    let end = request.selection.end.clamp(start, len);
    if !request.text.is_char_boundary(start) || !request.text.is_char_boundary(end) {
        return Err(RefactorError::new("Invalid selection"));
    }
    let src = Source::new(request.text, lang);
    let draft = match kind {
        RefactorKind::IntroduceVariable => introduce_variable(&src, start..end)?,
        RefactorKind::IntroduceConstant => introduce_member(&src, start..end, true)?,
        RefactorKind::IntroduceField => introduce_member(&src, start..end, false)?,
        RefactorKind::ExtractMethod => extract_method(&src, start..end)?,
        RefactorKind::Inline => inline_variable(&src, start..end)?,
        RefactorKind::Rename => {
            return Err(RefactorError::new("Rename is performed in place"));
        }
        RefactorKind::ChangeSignature => {
            return Err(RefactorError::new("Change Signature is not available yet"));
        }
    };
    Ok(finish(kind, &src, draft))
}

// ---------------------------------------------------------------------------------------------
// Plan assembly
// ---------------------------------------------------------------------------------------------

enum Caret {
    /// Select all whole-word occurrences of this fresh name in the new text.
    Name(String),
    /// Place a caret at this pre-edit byte offset.
    At(usize),
}

struct Draft {
    edits: Vec<TextEdit>,
    caret: Caret,
    summary: String,
}

fn finish(kind: RefactorKind, src: &Source<'_>, draft: Draft) -> RefactorPlan {
    let edits = normalize_edits(src.text, draft.edits);
    let new_text = apply_edits_to_string(src.text, &edits);
    let selections = match draft.caret {
        Caret::Name(name) => {
            let lexed = Source::new(&new_text, src.lang);
            lexed
                .word_occurrences(&name, 0..new_text.len())
                .into_iter()
                .map(|s| s..s + name.len())
                .collect()
        }
        Caret::At(pos) => {
            let mapped = map_offset(&edits, pos);
            std::iter::once(mapped..mapped).collect()
        }
    };
    RefactorPlan {
        kind,
        edits,
        new_text,
        selections,
        summary: draft.summary,
    }
}

/// Sorts edits and merges touching / overlapping ones into a single replacement so the batch
/// is always accepted by the buffer (an insertion and a replacement at the same offset collide).
fn normalize_edits(text: &str, mut edits: Vec<TextEdit>) -> Vec<TextEdit> {
    edits.sort_by_key(|e| (e.range.start, e.range.end));
    let mut out: Vec<TextEdit> = Vec::with_capacity(edits.len());
    for edit in edits {
        if let Some(last) = out.last_mut()
            && edit.range.start <= last.range.end
        {
            let gap_end = edit.range.start.max(last.range.end);
            if edit.range.start >= last.range.end {
                last.replacement.push_str(&text[last.range.end..gap_end]);
            }
            last.replacement.push_str(&edit.replacement);
            last.range.end = last.range.end.max(edit.range.end);
            continue;
        }
        out.push(edit);
    }
    out
}

fn apply_edits_to_string(text: &str, edits: &[TextEdit]) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    let mut cursor = 0;
    for edit in edits {
        out.push_str(&text[cursor..edit.range.start]);
        out.push_str(&edit.replacement);
        cursor = edit.range.end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn map_offset(edits: &[TextEdit], pos: usize) -> usize {
    let mut delta: isize = 0;
    for edit in edits {
        if edit.range.end <= pos {
            delta += isize::try_from(edit.replacement.len()).unwrap_or(0)
                - isize::try_from(edit.range.len()).unwrap_or(0);
        } else if edit.range.start < pos {
            return pos
                .saturating_add_signed(delta)
                .min(edit.range.start.saturating_add_signed(delta));
        }
    }
    pos.saturating_add_signed(delta)
}

// ---------------------------------------------------------------------------------------------
// Lexical model
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Java,
    Kotlin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteKind {
    Code,
    Literal,
    Comment,
}

#[derive(Debug, Clone, Copy)]
struct Block {
    open: usize,
    close: usize,
}

struct Source<'a> {
    text: &'a str,
    bytes: &'a [u8],
    lang: Lang,
    kinds: Vec<ByteKind>,
    literals: Vec<Range<usize>>,
    blocks: Vec<Block>,
}

const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

const JAVA_KEYWORDS: &[&str] = &[
    "abstract",
    "assert",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extends",
    "final",
    "finally",
    "float",
    "for",
    "goto",
    "if",
    "implements",
    "import",
    "instanceof",
    "int",
    "interface",
    "long",
    "native",
    "new",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "short",
    "static",
    "strictfp",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "transient",
    "try",
    "void",
    "volatile",
    "while",
    "var",
    "record",
    "yield",
    "true",
    "false",
    "null",
    "fun",
    "val",
    "object",
    "when",
    "in",
    "is",
    "as",
    "typealias",
];

fn is_keyword(word: &str) -> bool {
    JAVA_KEYWORDS.contains(&word)
}

impl<'a> Source<'a> {
    fn new(text: &'a str, lang: Lang) -> Self {
        let bytes = text.as_bytes();
        let (kinds, literals) = lex(bytes);
        let mut blocks = Vec::new();
        let mut stack = Vec::new();
        for (i, &b) in bytes.iter().enumerate() {
            if kinds[i] != ByteKind::Code {
                continue;
            }
            match b {
                b'{' => stack.push(i),
                b'}' => {
                    if let Some(open) = stack.pop() {
                        blocks.push(Block { open, close: i });
                    }
                }
                _ => {}
            }
        }
        Self {
            text,
            bytes,
            lang,
            kinds,
            literals,
            blocks,
        }
    }

    fn is_code(&self, i: usize) -> bool {
        self.kinds.get(i) == Some(&ByteKind::Code)
    }

    fn code_byte(&self, i: usize) -> Option<u8> {
        self.is_code(i).then(|| self.bytes[i])
    }

    /// Blocks strictly containing `pos` (`open < pos <= close`), innermost first.
    fn enclosing_blocks(&self, range: &Range<usize>) -> Vec<Block> {
        let mut found: Vec<Block> = self
            .blocks
            .iter()
            .copied()
            .filter(|b| b.open < range.start && range.end <= b.close)
            .collect();
        found.sort_by_key(|b| b.close - b.open);
        found
    }

    /// Header text of a block: from the previous code `;`, `{` or `}` up to the `{`.
    fn header_start(&self, block: Block) -> usize {
        let mut i = block.open;
        while i > 0 {
            i -= 1;
            if let Some(b';' | b'{' | b'}') = self.code_byte(i) {
                return i + 1;
            }
        }
        0
    }

    fn header(&self, block: Block) -> &'a str {
        &self.text[self.header_start(block)..block.open]
    }

    fn is_type_block(&self, block: Block) -> bool {
        let words = code_words(self, self.header_start(block)..block.open);
        let has_type_kw = words
            .iter()
            .any(|w| matches!(*w, "class" | "interface" | "enum" | "record" | "object"));
        has_type_kw && !words.contains(&"new")
    }

    /// Innermost class / interface / enum / record / object body containing `range`.
    fn type_body(&self, range: &Range<usize>) -> Option<Block> {
        self.enclosing_blocks(range)
            .into_iter()
            .find(|b| self.is_type_block(*b))
    }

    /// Body of the method / function directly declared in a type (or at Kotlin top level)
    /// that contains `range`.
    fn method_body(&self, range: &Range<usize>) -> Option<Block> {
        let chain = self.enclosing_blocks(range);
        for (idx, block) in chain.iter().enumerate() {
            if self.is_type_block(*block) {
                return None;
            }
            let parent_is_type = chain.get(idx + 1).is_none_or(|p| self.is_type_block(*p));
            if parent_is_type && self.header(*block).contains('(') {
                return Some(*block);
            }
        }
        None
    }

    fn line_start(&self, pos: usize) -> usize {
        self.text[..pos].rfind('\n').map_or(0, |i| i + 1)
    }

    /// End of the line containing `pos`, including the trailing `\n` when present.
    fn line_end_inclusive(&self, pos: usize) -> usize {
        self.text[pos..]
            .find('\n')
            .map_or(self.text.len(), |i| pos + i + 1)
    }

    fn indent_of_line(&self, pos: usize) -> &'a str {
        let start = self.line_start(pos);
        let rest = &self.text[start..];
        let width = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        &rest[..width]
    }

    fn indent_unit(&self) -> &'static str {
        if self.text.lines().any(|l| l.starts_with('\t')) {
            "\t"
        } else {
            "    "
        }
    }

    fn literal_at(&self, pos: usize) -> Option<Range<usize>> {
        self.literals
            .iter()
            .find(|r| r.start <= pos && pos < r.end)
            .cloned()
    }

    /// Whole-word code occurrences of identifier `word` inside `range`.
    fn word_occurrences(&self, word: &str, range: Range<usize>) -> Vec<usize> {
        let mut out = Vec::new();
        if word.is_empty() {
            return out;
        }
        let hay = &self.text[range.clone()];
        let mut from = 0;
        while let Some(idx) = hay[from..].find(word) {
            let pos = range.start + from + idx;
            let end = pos + word.len();
            let before_ok = pos == 0 || !is_ident_byte(self.bytes[pos - 1]);
            let after_ok = end >= self.bytes.len() || !is_ident_byte(self.bytes[end]);
            if before_ok && after_ok && self.is_code(pos) {
                out.push(pos);
            }
            from += idx + word.len();
        }
        out
    }

    /// Variable usages of `name` in `range` (skips `.name` member accesses and `name(` calls).
    fn variable_usages(&self, name: &str, range: Range<usize>) -> Vec<usize> {
        self.word_occurrences(name, range)
            .into_iter()
            .filter(|&pos| {
                let prev = self.prev_code_byte(pos);
                let next = self.next_code_byte(pos + name.len());
                prev.map(|(_, b)| b) != Some(b'.') && next.map(|(_, b)| b) != Some(b'(')
            })
            .collect()
    }

    fn prev_code_byte(&self, pos: usize) -> Option<(usize, u8)> {
        let mut i = pos;
        while i > 0 {
            i -= 1;
            if self.kinds[i] == ByteKind::Comment {
                continue;
            }
            let b = self.bytes[i];
            if !b.is_ascii_whitespace() {
                return Some((i, b));
            }
        }
        None
    }

    fn next_code_byte(&self, pos: usize) -> Option<(usize, u8)> {
        let mut i = pos;
        while i < self.bytes.len() {
            if self.kinds[i] != ByteKind::Comment && !self.bytes[i].is_ascii_whitespace() {
                return Some((i, self.bytes[i]));
            }
            i += 1;
        }
        None
    }

    /// Whether `name` (an occurrence at `pos`) is written to.
    fn is_assignment_at(&self, pos: usize, name: &str) -> bool {
        let after = pos + name.len();
        if let Some((i, b)) = self.next_code_byte(after) {
            let next = self.bytes.get(i + 1).copied();
            let next2 = self.bytes.get(i + 2).copied();
            match b {
                b'=' if next != Some(b'=') => return true,
                b'+' | b'-' if next == Some(b) || next == Some(b'=') => return true,
                b'*' | b'/' | b'%' | b'&' | b'|' | b'^' if next == Some(b'=') => return true,
                b'<' | b'>' if next == Some(b) && next2 == Some(b'=') => return true,
                _ => {}
            }
        }
        if let Some((i, b)) = self.prev_code_byte(pos)
            && matches!(b, b'+' | b'-')
            && i > 0
            && self.bytes[i - 1] == b
        {
            return true;
        }
        false
    }

    /// Whether `range` has balanced `()`, `[]` and `{}` in code.
    fn is_balanced(&self, range: &Range<usize>) -> bool {
        let mut stack = Vec::new();
        for i in range.clone() {
            let Some(b) = self.code_byte(i) else { continue };
            match b {
                b'(' | b'[' | b'{' => stack.push(b),
                b')' | b']' | b'}' => {
                    let want = match b {
                        b')' => b'(',
                        b']' => b'[',
                        _ => b'{',
                    };
                    if stack.pop() != Some(want) {
                        return false;
                    }
                }
                _ => {}
            }
        }
        stack.is_empty()
    }

    fn contains_code_byte(&self, range: &Range<usize>, needle: u8) -> bool {
        range.clone().any(|i| self.code_byte(i) == Some(needle))
    }

    fn matching_open_paren(&self, close: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut i = close + 1;
        while i > 0 {
            i -= 1;
            match self.code_byte(i) {
                Some(b')' | b']') => depth += 1,
                Some(b'(' | b'[') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn matching_close_paren(&self, open: usize) -> Option<usize> {
        let mut depth = 0usize;
        for i in open..self.bytes.len() {
            match self.code_byte(i) {
                Some(b'(' | b'[') => depth += 1,
                Some(b')' | b']') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// Classifies every byte as code, literal or comment and records literal spans.
fn lex(bytes: &[u8]) -> (Vec<ByteKind>, Vec<Range<usize>>) {
    let mut kinds = vec![ByteKind::Code; bytes.len()];
    let mut literals = Vec::new();
    let mut i = 0;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if b == b'/' && next == Some(b'/') {
            let end = bytes[i..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(n, |p| i + p);
            kinds[i..end].fill(ByteKind::Comment);
            i = end;
        } else if b == b'/' && next == Some(b'*') {
            let end = find_seq(bytes, i + 2, b"*/").map_or(n, |p| p + 2);
            kinds[i..end].fill(ByteKind::Comment);
            i = end;
        } else if bytes[i..].starts_with(b"\"\"\"") {
            let end = find_seq(bytes, i + 3, b"\"\"\"").map_or(n, |p| p + 3);
            kinds[i..end].fill(ByteKind::Literal);
            literals.push(i..end);
            i = end;
        } else if b == b'"' || b == b'\'' {
            let mut j = i + 1;
            while j < n && bytes[j] != b && bytes[j] != b'\n' {
                if bytes[j] == b'\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = (j + 1).min(n);
            kinds[i..end].fill(ByteKind::Literal);
            literals.push(i..end);
            i = end;
        } else {
            i += 1;
        }
    }
    (kinds, literals)
}

fn find_seq(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from >= bytes.len() {
        return None;
    }
    bytes[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

/// Identifier words in code inside `range`.
fn code_words<'a>(src: &Source<'a>, range: Range<usize>) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut i = range.start;
    while i < range.end {
        if src.is_code(i) && is_ident_byte(src.bytes[i]) && !src.bytes[i].is_ascii_digit() {
            let start = i;
            while i < range.end && src.is_code(i) && is_ident_byte(src.bytes[i]) {
                i += 1;
            }
            out.push(&src.text[start..i]);
        } else if src.is_code(i) && src.bytes[i].is_ascii_digit() {
            while i < range.end && is_ident_byte(src.bytes[i]) {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Identifier range touching `pos` (caret inside or right after it).
fn identifier_at(text: &str, pos: usize) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let pos = pos.min(bytes.len());
    let mut start = pos;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    (start < end && !bytes[start].is_ascii_digit()).then_some(start..end)
}

// ---------------------------------------------------------------------------------------------
// Expressions, types and names
// ---------------------------------------------------------------------------------------------

/// Resolves the expression to extract: the trimmed selection, or the literal / call chain at
/// the caret.
fn expression_range(src: &Source<'_>, selection: Range<usize>) -> RefactorResult<Range<usize>> {
    if !selection.is_empty() {
        let raw = &src.text[selection.clone()];
        let lead = raw.len() - raw.trim_start().len();
        let mut trimmed = raw.trim();
        if src.lang == Lang::Java || trimmed.ends_with(';') {
            trimmed = trimmed.trim_end_matches(';').trim_end();
        }
        let start = selection.start + lead;
        let range = start..start + trimmed.len();
        if range.is_empty()
            || !src.is_balanced(&range)
            || src.contains_code_byte(&range, b';')
            || src.contains_code_byte(&range, b'{')
        {
            return Err(RefactorError::new("Select an expression"));
        }
        return Ok(range);
    }
    let pos = selection.start;
    if let Some(lit) = src.literal_at(pos) {
        return Ok(lit);
    }
    if pos > 0
        && let Some(lit) = src.literal_at(pos - 1)
        && lit.end == pos
    {
        return Ok(lit);
    }
    let Some(ident) = identifier_at(src.text, pos).filter(|r| src.is_code(r.start)) else {
        if let Some(num) = number_at(src, pos) {
            return Ok(num);
        }
        return Err(RefactorError::new("No expression at caret"));
    };
    let mut start = ident.start;
    let mut end = ident.end;
    // Right: the call arguments of the identifier under the caret (not further segments).
    if let Some((open, b'(')) = src.next_code_byte(end)
        && let Some(close) = src.matching_close_paren(open)
    {
        end = close + 1;
    }
    // Left: qualifiers `a.b.` and `foo().`.
    while let Some((dot, b'.')) = src.prev_code_byte(start) {
        match src.prev_code_byte(dot) {
            Some((i, b')')) => {
                let Some(open) = src.matching_open_paren(i) else {
                    break;
                };
                let Some(id) = src
                    .prev_code_byte(open)
                    .and_then(|(j, _)| identifier_at(src.text, j + 1))
                else {
                    break;
                };
                start = id.start;
            }
            Some((i, b)) if is_ident_byte(b) => {
                let Some(id) = identifier_at(src.text, i + 1) else {
                    break;
                };
                start = id.start;
            }
            _ => break,
        }
    }
    if let Some((i, _)) = src.prev_code_byte(start)
        && let Some(kw) = identifier_at(src.text, i + 1)
        && &src.text[kw.clone()] == "new"
    {
        start = kw.start;
    }
    let word = &src.text[ident.clone()];
    if start == ident.start && end == ident.end && is_keyword(word) {
        return Err(RefactorError::new("No expression at caret"));
    }
    Ok(start..end)
}

fn number_at(src: &Source<'_>, pos: usize) -> Option<Range<usize>> {
    let bytes = src.bytes;
    let is_num = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'_';
    let mut start = pos.min(bytes.len());
    while start > 0 && is_num(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos.min(bytes.len());
    while end < bytes.len() && is_num(bytes[end]) {
        end += 1;
    }
    (start < end && bytes[start].is_ascii_digit() && src.is_code(start)).then_some(start..end)
}

/// Type of a literal expression in the target language (`None` when not a plain literal).
fn literal_type(expr: &str, lang: Lang) -> Option<&'static str> {
    let java = lang == Lang::Java;
    let e = expr.trim();
    if e.starts_with('"') {
        return Some("String");
    }
    if e.starts_with('\'') {
        return Some(if java { "char" } else { "Char" });
    }
    if e == "true" || e == "false" {
        return Some(if java { "boolean" } else { "Boolean" });
    }
    let digits = e.strip_prefix('-').unwrap_or(e);
    if !digits.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    if !digits
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
    {
        return None;
    }
    let lower = digits.to_ascii_lowercase();
    let hex = lower.starts_with("0x");
    Some(if lower.ends_with('l') {
        if java { "long" } else { "Long" }
    } else if !hex && lower.ends_with('f') {
        if java { "float" } else { "Float" }
    } else if lower.contains('.') || (!hex && (lower.contains('e') || lower.ends_with('d'))) {
        if java { "double" } else { "Double" }
    } else if java {
        "int"
    } else {
        "Int"
    })
}

/// Declared type when `expr` is exactly the initializer of a typed local / field declaration.
fn initializer_declared_type(src: &Source<'_>, expr: &Range<usize>) -> Option<String> {
    let (eq, b) = src.prev_code_byte(expr.start)?;
    if b != b'=' {
        return None;
    }
    if let Some((_, p)) = src.prev_code_byte(eq)
        && matches!(p, b'=' | b'!' | b'<' | b'>')
    {
        return None;
    }
    match src.next_code_byte(expr.end) {
        None | Some((_, b';')) => {}
        Some(_) if src.lang == Lang::Kotlin => {}
        Some(_) => return None,
    }
    let (name_end, _) = src.prev_code_byte(eq)?;
    let name = identifier_at(src.text, name_end + 1)?;
    match src.lang {
        Lang::Java => {
            let ty = java_type_before(src, name.start)?;
            (ty != "var").then_some(ty)
        }
        Lang::Kotlin => {
            let between = src.text[name.end..eq].trim();
            between
                .strip_prefix(':')
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty())
        }
    }
}

/// Java type expression ending right before identifier at `name_start` (`List<String>`,
/// `int[]`, `a.b.C`), or `None` when the identifier is not a declared name.
fn java_type_before(src: &Source<'_>, name_start: usize) -> Option<String> {
    let (last, b) = src.prev_code_byte(name_start)?;
    let mut start = match b {
        b'>' => {
            let mut depth = 0i32;
            let mut i = last + 1;
            let mut found = None;
            while i > 0 {
                i -= 1;
                match src.code_byte(i) {
                    Some(b'>') => depth += 1,
                    Some(b'<') => {
                        depth -= 1;
                        if depth == 0 {
                            found = Some(i);
                            break;
                        }
                    }
                    Some(b';' | b'{' | b'}' | b'(' | b'=') => return None,
                    _ => {}
                }
            }
            let lt = found?;
            let (id_end, _) = src.prev_code_byte(lt)?;
            identifier_at(src.text, id_end + 1)?.start
        }
        b']' => {
            let mut i = last;
            loop {
                let (prev, pb) = src.prev_code_byte(i)?;
                if pb == b'[' {
                    let (before, bb) = src.prev_code_byte(prev)?;
                    if bb == b']' {
                        i = before;
                        continue;
                    }
                    break identifier_at(src.text, before + 1)?.start;
                }
                i = prev;
            }
        }
        _ if is_ident_byte(b) => {
            let id = identifier_at(src.text, last + 1)?;
            let word = &src.text[id.clone()];
            if is_keyword(word)
                && !matches!(
                    word,
                    "int"
                        | "long"
                        | "short"
                        | "byte"
                        | "char"
                        | "boolean"
                        | "float"
                        | "double"
                        | "var"
                )
            {
                return None;
            }
            id.start
        }
        _ => return None,
    };
    // Qualified type names: `java.util.List`.
    while let Some((dot, b'.')) = src.prev_code_byte(start) {
        let (id_end, _) = src.prev_code_byte(dot)?;
        start = identifier_at(src.text, id_end + 1)?.start;
    }
    let ty: String = src.text[start..name_start]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let first_word = ty
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
        .next()?;
    if first_word.is_empty() {
        return None;
    }
    Some(ty)
}

fn to_lower_camel(words: &[String]) -> String {
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        let lower = w.to_ascii_lowercase();
        if i == 0 {
            out.push_str(&lower);
        } else {
            let mut chars = lower.chars();
            if let Some(c) = chars.next() {
                out.push(c.to_ascii_uppercase());
                out.push_str(chars.as_str());
            }
        }
    }
    out
}

fn lower_first(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |c| {
        let mut out = c.to_ascii_lowercase().to_string();
        out.push_str(chars.as_str());
        out
    })
}

/// Suggests a `lowerCamel` name for `expr` (`user.getName()` → `name`, `"Hello world"` →
/// `helloWorld`, `new StringBuilder()` → `stringBuilder`).
fn suggest_name(expr: &str) -> String {
    let e = expr.trim();
    let fallback = || "value".to_owned();
    if let Some(inner) = e.strip_prefix('"') {
        let words: Vec<String> = inner
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty() && !w.starts_with(|c: char| c.is_ascii_digit()))
            .take(3)
            .map(str::to_owned)
            .collect();
        return if words.is_empty() {
            fallback()
        } else {
            to_lower_camel(&words)
        };
    }
    if let Some(rest) = e.strip_prefix("new ") {
        let ty: String = rest
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        return if ty.is_empty() {
            fallback()
        } else {
            lower_first(&ty)
        };
    }
    // Last identifier segment of a call chain.
    let head = e.find('(').map_or(e, |p| {
        // Use the segment before the *last* top-level call.
        let last_open = e.rfind('(').unwrap_or(p);
        &e[..last_open]
    });
    let segment = head
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|s| !s.is_empty())
        .unwrap_or("");
    if segment.is_empty()
        || segment.starts_with(|c: char| c.is_ascii_digit())
        || e.bytes()
            .any(|b| matches!(b, b'+' | b'-' | b'*' | b'/' | b'%' | b'?' | b'<' | b'>'))
    {
        return fallback();
    }
    for prefix in ["get", "is", "has"] {
        if let Some(rest) = segment.strip_prefix(prefix)
            && rest.starts_with(|c: char| c.is_ascii_uppercase())
        {
            return lower_first(rest);
        }
    }
    let name = lower_first(segment);
    if is_keyword(&name) { fallback() } else { name }
}

fn to_upper_snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_uppercase());
    }
    out
}

/// Makes `base` unique as a whole word in the document (`value`, `value1`, `value2`, ...).
fn unique_name(src: &Source<'_>, base: &str) -> String {
    let taken = |name: &str| {
        let bytes = src.bytes;
        let mut from = 0;
        while let Some(idx) = src.text[from..].find(name) {
            let pos = from + idx;
            let end = pos + name.len();
            let before_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
            let after_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
            if before_ok && after_ok {
                return true;
            }
            from = end;
        }
        is_keyword(name)
    };
    if !taken(base) {
        return base.to_owned();
    }
    (1..10_000)
        .map(|n| format!("{base}{n}"))
        .find(|n| !taken(n))
        .unwrap_or_else(|| base.to_owned())
}

/// Whether `expr` can be evaluated several times without side effects (no calls, no `new`,
/// no increments / assignments).
fn is_pure_expression(expr: &str) -> bool {
    !expr.contains('(') && !expr.contains("++") && !expr.contains("--") && !expr.contains('=')
}

/// Exact-text occurrences of `expr` in `range` aligned to token boundaries and outside comments.
fn expression_occurrences(src: &Source<'_>, expr: &str, range: Range<usize>) -> Vec<usize> {
    let mut out = Vec::new();
    let hay = &src.text[range.clone()];
    let first = expr.as_bytes().first().copied().unwrap_or(b' ');
    let last = expr.as_bytes().last().copied().unwrap_or(b' ');
    let mut from = 0;
    while let Some(idx) = hay[from..].find(expr) {
        let pos = range.start + from + idx;
        let end = pos + expr.len();
        let start_ok = match src.kinds[pos] {
            ByteKind::Code => true,
            ByteKind::Literal => src.literals.iter().any(|r| r.start == pos),
            ByteKind::Comment => false,
        };
        let before_ok = !is_ident_byte(first) || pos == 0 || !is_ident_byte(src.bytes[pos - 1]);
        let after_ok =
            !is_ident_byte(last) || end >= src.bytes.len() || !is_ident_byte(src.bytes[end]);
        let not_member = pos == 0 || src.bytes[pos - 1] != b'.';
        if start_ok && before_ok && after_ok && not_member {
            out.push(pos);
            from += idx + expr.len();
        } else {
            from += idx + 1;
        }
        if from >= hay.len() {
            break;
        }
    }
    out
}

/// Start of the statement containing `pos` inside `block` (after the previous `;`, `{`, `}`).
fn statement_start(src: &Source<'_>, pos: usize, block: Block) -> usize {
    let mut depth = 0usize;
    let mut i = pos;
    while i > block.open + 1 {
        i -= 1;
        match src.code_byte(i) {
            Some(b')' | b']') => depth += 1,
            Some(b'(' | b'[') => depth = depth.saturating_sub(1),
            Some(b';' | b'{' | b'}') if depth == 0 => {
                return src.next_code_byte(i + 1).map_or(pos, |(p, _)| p.min(pos));
            }
            Some(b'\n') if depth == 0 && src.lang == Lang::Kotlin => {
                // Kotlin statements end at a newline unless the line continues an expression.
                let cont = src
                    .prev_code_byte(i)
                    .is_some_and(|(_, b)| matches!(b, b'=' | b'.' | b',' | b'(' | b'+' | b'-'));
                if !cont {
                    return src.next_code_byte(i + 1).map_or(pos, |(p, _)| p.min(pos));
                }
            }
            _ => {}
        }
    }
    src.next_code_byte(block.open + 1)
        .map_or(pos, |(p, _)| p.min(pos))
}

// ---------------------------------------------------------------------------------------------
// Introduce Variable / Constant / Field
// ---------------------------------------------------------------------------------------------

fn introduce_variable(src: &Source<'_>, selection: Range<usize>) -> RefactorResult<Draft> {
    let expr_range = expression_range(src, selection)?;
    let method = src
        .method_body(&expr_range)
        .ok_or_else(|| RefactorError::new("Introduce Variable works inside a method body"))?;
    let block = src
        .enclosing_blocks(&expr_range)
        .into_iter()
        .next()
        .unwrap_or(method);
    let expr = &src.text[expr_range.clone()];
    let stmt = statement_start(src, expr_range.start, block);
    let name = unique_name(src, &suggest_name(expr));
    let indent = src.indent_of_line(stmt);
    let decl = match src.lang {
        Lang::Java => format!("var {name} = {expr};\n{indent}"),
        Lang::Kotlin => format!("val {name} = {expr}\n{indent}"),
    };
    let mut edits = vec![TextEdit::new(stmt..stmt, decl)];
    let occurrences = if is_pure_expression(expr) {
        expression_occurrences(src, expr, stmt..block.close)
    } else {
        vec![expr_range.start]
    };
    for pos in occurrences {
        edits.push(TextEdit::new(pos..pos + expr.len(), name.clone()));
    }
    Ok(Draft {
        edits,
        summary: format!("Introduced variable '{name}'"),
        caret: Caret::Name(name),
    })
}

fn introduce_member(
    src: &Source<'_>,
    selection: Range<usize>,
    constant: bool,
) -> RefactorResult<Draft> {
    let what = if constant { "Constant" } else { "Field" };
    let expr_range = expression_range(src, selection)?;
    let class = src
        .type_body(&expr_range)
        .ok_or_else(|| RefactorError::new(format!("Introduce {what} works inside a class")))?;
    let expr = &src.text[expr_range.clone()];
    let ty = literal_type(expr, src.lang)
        .map(str::to_owned)
        .or_else(|| initializer_declared_type(src, &expr_range));
    let base = suggest_name(expr);
    let name = if constant {
        unique_name(src, &to_upper_snake(&base))
    } else {
        unique_name(src, &base)
    };
    let member_indent = format!("{}{}", src.indent_of_line(class.open), src.indent_unit());
    let is_object = code_words(src, src.header_start(class)..class.open).contains(&"object");
    let is_const_literal =
        literal_type(expr, src.lang).is_some() && !(expr.starts_with('"') && expr.contains('$'));
    let decl = match src.lang {
        Lang::Java => {
            let ty = ty.ok_or_else(|| {
                RefactorError::new(format!(
                    "Cannot infer the type of '{expr}'; select a literal or a typed initializer"
                ))
            })?;
            if constant {
                format!("private static final {ty} {name} = {expr};")
            } else {
                format!("private {ty} {name} = {expr};")
            }
        }
        Lang::Kotlin => {
            if constant && is_object && is_const_literal {
                format!("private const val {name} = {expr}")
            } else {
                format!("private val {name} = {expr}")
            }
        }
    };
    let insert_at = class.open + 1;
    let mut edits = vec![TextEdit::new(
        insert_at..insert_at,
        format!("\n{member_indent}{decl}\n"),
    )];
    let occurrences = if is_pure_expression(expr) {
        expression_occurrences(src, expr, insert_at..class.close)
    } else {
        vec![expr_range.start]
    };
    for pos in occurrences {
        edits.push(TextEdit::new(pos..pos + expr.len(), name.clone()));
    }
    Ok(Draft {
        edits,
        summary: format!("Introduced {} '{name}'", what.to_ascii_lowercase()),
        caret: Caret::Name(name),
    })
}

// ---------------------------------------------------------------------------------------------
// Local declarations
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct LocalDecl {
    name: String,
    /// Declared type (`None` when inferred: Java `var`, Kotlin without annotation).
    ty: Option<String>,
    /// Byte offset of the name.
    name_pos: usize,
    /// Start of the declaration statement (type / `val` keyword).
    decl_start: usize,
    /// Initializer range, when present.
    init: Option<Range<usize>>,
    /// End of the declaration statement (after `;` for Java).
    decl_end: usize,
    /// Kotlin `var` (mutable) declaration.
    kotlin_var: bool,
}

/// End of the initializer starting at `from`: the next `;` (Java) or end of line (Kotlin) at
/// bracket depth zero.
fn initializer_end(src: &Source<'_>, from: usize, limit: usize) -> usize {
    let mut depth = 0usize;
    let mut i = from;
    while i < limit {
        match src.code_byte(i) {
            Some(b'(' | b'[' | b'{') => depth += 1,
            Some(b')' | b']' | b'}') => {
                if depth == 0 {
                    return i;
                }
                depth -= 1;
            }
            Some(b';' | b',') if depth == 0 => return i,
            Some(b'\n') if depth == 0 && src.lang == Lang::Kotlin => {
                let cont = src.prev_code_byte(i).is_some_and(|(_, b)| {
                    matches!(b, b'=' | b'.' | b',' | b'+' | b'-' | b'*' | b'/')
                }) || src
                    .next_code_byte(i)
                    .is_some_and(|(_, b)| matches!(b, b'.' | b'?'));
                if !cont {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    limit
}

/// Local declarations inside `range` (method body statements).
#[allow(
    clippy::too_many_lines,
    reason = "one lexical pass with a Java and a Kotlin branch reads best in one place"
)]
fn local_declarations(src: &Source<'_>, range: Range<usize>) -> Vec<LocalDecl> {
    let mut out = Vec::new();
    let mut i = range.start;
    while i < range.end {
        if !src.is_code(i) || !is_ident_byte(src.bytes[i]) || src.bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let Some(id) = identifier_at(src.text, i) else {
            i += 1;
            continue;
        };
        i = id.end;
        if id.start > 0 && is_ident_byte(src.bytes[id.start - 1]) {
            continue;
        }
        let word = &src.text[id.clone()];
        match src.lang {
            Lang::Kotlin => {
                if word != "val" && word != "var" {
                    continue;
                }
                let Some((n, b)) = src.next_code_byte(id.end) else {
                    continue;
                };
                if !is_ident_byte(b) {
                    continue;
                }
                let Some(name) = identifier_at(src.text, n) else {
                    continue;
                };
                let mut ty = None;
                let mut cursor = name.end;
                if let Some((c, b':')) = src.next_code_byte(name.end) {
                    let end = src.text[c + 1..range.end]
                        .find(['=', '\n'])
                        .map_or(range.end, |p| c + 1 + p);
                    ty = Some(src.text[c + 1..end].trim().to_owned());
                    cursor = end;
                }
                let (init, decl_end) = match src.next_code_byte(cursor) {
                    Some((eq, b'=')) => {
                        let end = initializer_end(src, eq + 1, range.end);
                        let s = src.next_code_byte(eq + 1).map_or(end, |(p, _)| p.min(end));
                        (Some(s..trim_end_pos(src.text, s, end)), end)
                    }
                    _ => (None, cursor),
                };
                out.push(LocalDecl {
                    name: src.text[name.clone()].to_owned(),
                    ty,
                    name_pos: name.start,
                    decl_start: id.start,
                    init,
                    decl_end,
                    kotlin_var: word == "var",
                });
                i = name.end;
            }
            Lang::Java => {
                if is_keyword(word) {
                    continue;
                }
                let Some((n, b)) = src.next_code_byte(id.end) else {
                    continue;
                };
                let follows_decl = matches!(b, b'=' | b';' | b':' | b',' | b')')
                    && !(b == b'=' && src.bytes.get(n + 1) == Some(&b'='));
                if !follows_decl {
                    continue;
                }
                let Some(ty) = java_type_before(src, id.start) else {
                    continue;
                };
                // Walk back to the type start to locate the statement start.
                let decl_start = {
                    let mut s = id.start;
                    let target_len = ty.len();
                    let mut cand = s;
                    while cand > range.start {
                        cand -= 1;
                        let slice: String = src.text[cand..id.start]
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ");
                        if slice.len() >= target_len {
                            s = cand;
                            break;
                        }
                    }
                    let mut start = s;
                    if let Some((p, _)) = src.prev_code_byte(start)
                        && let Some(kw) = identifier_at(src.text, p + 1)
                        && &src.text[kw.clone()] == "final"
                    {
                        start = kw.start;
                    }
                    start
                };
                let (init, decl_end) = if b == b'=' {
                    let end = initializer_end(src, n + 1, range.end);
                    let s = src.next_code_byte(n + 1).map_or(end, |(p, _)| p.min(end));
                    let after = if src.code_byte(end) == Some(b';') {
                        end + 1
                    } else {
                        end
                    };
                    (Some(s..trim_end_pos(src.text, s, end)), after)
                } else if b == b';' {
                    (None, n + 1)
                } else {
                    (None, id.end)
                };
                out.push(LocalDecl {
                    name: word.to_owned(),
                    ty: (ty != "var").then_some(ty),
                    name_pos: id.start,
                    decl_start,
                    init,
                    decl_end,
                    kotlin_var: false,
                });
            }
        }
    }
    out
}

fn trim_end_pos(text: &str, start: usize, end: usize) -> usize {
    start + text[start..end].trim_end().len()
}

/// Parameters of the method whose body is `body` (`name`, declared type).
fn method_params(src: &Source<'_>, body: Block) -> Vec<(String, Option<String>)> {
    let header_start = src.header_start(body);
    let Some(open) = (header_start..body.open).find(|&i| src.code_byte(i) == Some(b'(')) else {
        return Vec::new();
    };
    let Some(close) = src.matching_close_paren(open) else {
        return Vec::new();
    };
    let inner = &src.text[open + 1..close];
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    let bytes = inner.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'<' | b'(' | b'[' => depth += 1,
            b'>' | b')' | b']' => depth -= 1,
            b',' if depth == 0 => {
                params.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    params.push(&inner[start..]);
    params
        .into_iter()
        .filter_map(|p| {
            let p = p.trim();
            if p.is_empty() {
                return None;
            }
            match src.lang {
                Lang::Kotlin => {
                    let p = p.split('=').next().unwrap_or(p);
                    let (name, ty) = p.split_once(':')?;
                    let name = name.split_whitespace().last()?.to_owned();
                    Some((name, Some(ty.trim().to_owned())))
                }
                Lang::Java => {
                    let cleaned: Vec<&str> = p
                        .split_whitespace()
                        .filter(|w| !w.starts_with('@') && *w != "final")
                        .collect();
                    let (name, ty) = cleaned.split_last()?;
                    Some(((*name).to_owned(), Some(ty.join(" "))))
                }
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Extract Method
// ---------------------------------------------------------------------------------------------

#[allow(
    clippy::too_many_lines,
    reason = "validation, data-flow analysis and code generation of one refactoring"
)]
fn extract_method(src: &Source<'_>, selection: Range<usize>) -> RefactorResult<Draft> {
    let raw = &src.text[selection.clone()];
    if raw.trim().is_empty() {
        return Err(RefactorError::new("Select statements to extract"));
    }
    let first = selection.start + (raw.len() - raw.trim_start().len());
    let last = selection.start + raw.trim_end().len();
    let line_start = src.line_start(first);
    if !src.text[line_start..first].trim().is_empty() {
        return Err(RefactorError::new("Select whole statements"));
    }
    let line_end = src.line_end_inclusive(last.saturating_sub(1).max(first));
    let rest_of_line = &src.text[last..line_end];
    if !rest_of_line.trim().is_empty() && !rest_of_line.trim_start().starts_with("//") {
        return Err(RefactorError::new("Select whole statements"));
    }
    let body_range = line_start..line_end;
    let method = src
        .method_body(&(first..last))
        .ok_or_else(|| RefactorError::new("Extract Method works inside a method body"))?;
    if !src.is_balanced(&(first..last)) {
        return Err(RefactorError::new("Selection is not a complete block"));
    }
    if src.lang == Lang::Java {
        let end_ok = src
            .prev_code_byte(last)
            .is_some_and(|(_, b)| matches!(b, b';' | b'}'));
        if !end_ok {
            return Err(RefactorError::new("Select whole statements"));
        }
    }
    let words = code_words(src, first..last);
    if words.contains(&"return") {
        return Err(RefactorError::new(
            "Cannot extract a block containing 'return'",
        ));
    }
    let has_loop = words
        .iter()
        .any(|w| matches!(*w, "for" | "while" | "do" | "switch"));
    if !has_loop && words.iter().any(|w| matches!(*w, "break" | "continue")) {
        return Err(RefactorError::new(
            "Cannot extract 'break' / 'continue' without its loop",
        ));
    }

    let mut outer: Vec<(String, Option<String>, Option<Range<usize>>)> = method_params(src, method)
        .into_iter()
        .map(|(n, t)| (n, t, None))
        .collect();
    for decl in local_declarations(src, method.open + 1..first) {
        outer.retain(|(n, _, _)| *n != decl.name);
        outer.push((decl.name, decl.ty, decl.init));
    }
    let inner_decls = local_declarations(src, first..last);
    let mut params = Vec::new();
    for (name, ty, init) in &outer {
        if inner_decls
            .iter()
            .any(|d| d.name == *name && d.name_pos < first)
        {
            continue;
        }
        let usages = src.variable_usages(name, first..last);
        if usages.is_empty() {
            continue;
        }
        if usages.iter().any(|&p| src.is_assignment_at(p, name)) {
            return Err(RefactorError::new(format!(
                "Cannot extract: local variable '{name}' is modified in the selection"
            )));
        }
        let ty = ty
            .clone()
            .or_else(|| {
                init.as_ref()
                    .and_then(|r| literal_type(&src.text[r.clone()], src.lang))
                    .map(str::to_owned)
            })
            .ok_or_else(|| {
                RefactorError::new(format!("Cannot infer the type of local variable '{name}'"))
            })?;
        params.push((name.clone(), ty));
    }
    let outputs: Vec<&LocalDecl> = inner_decls
        .iter()
        .filter(|d| !src.variable_usages(&d.name, last..method.close).is_empty())
        .collect();
    if outputs.len() > 1 {
        let names: Vec<&str> = outputs.iter().map(|d| d.name.as_str()).collect();
        return Err(RefactorError::new(format!(
            "Cannot extract: several variables are used afterwards ({})",
            names.join(", ")
        )));
    }
    let output = outputs.first().copied();
    let output_ty = match output {
        Some(d) => Some(
            d.ty.clone()
                .or_else(|| {
                    d.init
                        .as_ref()
                        .and_then(|r| literal_type(&src.text[r.clone()], src.lang))
                        .map(str::to_owned)
                })
                .ok_or_else(|| {
                    RefactorError::new(format!("Cannot infer the type of '{}'", d.name))
                })?,
        ),
        None => None,
    };

    let name = unique_name(src, "extracted");
    let unit = src.indent_unit();
    let member_indent = src.indent_of_line(method.close).to_owned();
    let body_indent = format!("{member_indent}{unit}");
    let call_indent = src.indent_of_line(first).to_owned();
    let common = src.text[body_range.clone()]
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);
    let mut body = String::new();
    for line in src.text[body_range.clone()].lines() {
        if line.trim().is_empty() {
            body.push('\n');
        } else {
            body.push_str(&body_indent);
            body.push_str(&line[common.min(line.len())..]);
            body.push('\n');
        }
    }
    let args: Vec<&str> = params.iter().map(|(n, _)| n.as_str()).collect();
    let args = args.join(", ");
    let is_static = code_words(src, src.header_start(method)..method.open).contains(&"static");
    let (method_text, call) = match src.lang {
        Lang::Java => {
            let sig: Vec<String> = params.iter().map(|(n, t)| format!("{t} {n}")).collect();
            let ret = output_ty.as_deref().unwrap_or("void");
            let modifiers = if is_static {
                "private static"
            } else {
                "private"
            };
            let mut text = format!(
                "\n\n{member_indent}{modifiers} {ret} {name}({}) {{\n{body}",
                sig.join(", ")
            );
            let call = match output {
                Some(d) => {
                    let _ = writeln!(text, "{body_indent}return {};", d.name);
                    format!("{ret} {} = {name}({args});", d.name)
                }
                None => format!("{name}({args});"),
            };
            let _ = write!(text, "{member_indent}}}");
            (text, call)
        }
        Lang::Kotlin => {
            let sig: Vec<String> = params.iter().map(|(n, t)| format!("{n}: {t}")).collect();
            let ret = output_ty
                .as_deref()
                .map_or_else(String::new, |t| format!(": {t}"));
            let mut text = format!(
                "\n\n{member_indent}private fun {name}({}){ret} {{\n{body}",
                sig.join(", ")
            );
            let call = match output {
                Some(d) => {
                    let _ = writeln!(text, "{body_indent}return {}", d.name);
                    let kw = if d.kotlin_var { "var" } else { "val" };
                    format!("{kw} {} = {name}({args})", d.name)
                }
                None => format!("{name}({args})"),
            };
            let _ = write!(text, "{member_indent}}}");
            (text, call)
        }
    };
    let newline = if src.text[body_range.clone()].ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let edits = vec![
        TextEdit::new(body_range, format!("{call_indent}{call}{newline}")),
        TextEdit::new(method.close + 1..method.close + 1, method_text),
    ];
    Ok(Draft {
        edits,
        summary: format!("Extracted method '{name}'"),
        caret: Caret::Name(name),
    })
}

// ---------------------------------------------------------------------------------------------
// Inline Variable
// ---------------------------------------------------------------------------------------------

/// Whether `init` needs parentheses when substituted next to other operators.
fn is_compound_expression(src: &Source<'_>, init: &Range<usize>) -> bool {
    let mut depth = 0usize;
    for i in init.clone() {
        match src.code_byte(i) {
            Some(b'(' | b'[' | b'{') => depth += 1,
            Some(b')' | b']' | b'}') => depth = depth.saturating_sub(1),
            Some(
                b'+' | b'-' | b'*' | b'/' | b'%' | b'?' | b':' | b'&' | b'|' | b'^' | b'<' | b'>'
                | b'=' | b'!',
            ) if depth == 0 => {
                // A leading unary minus on a literal is still atomic.
                if i == init.start && src.bytes[i] == b'-' {
                    continue;
                }
                return true;
            }
            Some(b' ') if depth == 0 => {
                let rest = &src.text[i..init.end];
                if rest.trim_start().starts_with("instanceof")
                    || rest.trim_start().starts_with("as ")
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn usage_needs_parens(src: &Source<'_>, pos: usize, len: usize) -> bool {
    let prev = src.prev_code_byte(pos).map(|(_, b)| b);
    let next = src.next_code_byte(pos + len).map(|(_, b)| b);
    let prev_safe = matches!(prev, Some(b'(' | b',' | b'=' | b'{' | b'[')) || {
        src.prev_code_byte(pos)
            .and_then(|(i, _)| identifier_at(src.text, i + 1))
            .is_some_and(|r| &src.text[r] == "return")
    };
    let next_safe = matches!(next, Some(b')' | b',' | b';' | b']' | b'}') | None)
        || (src.lang == Lang::Kotlin && src.text[pos + len..].starts_with('\n'));
    !(prev_safe && next_safe)
}

fn inline_variable(src: &Source<'_>, selection: Range<usize>) -> RefactorResult<Draft> {
    let ident = identifier_at(src.text, selection.start)
        .filter(|r| src.is_code(r.start))
        .ok_or_else(|| RefactorError::new("Place the caret on a local variable to inline"))?;
    let name = &src.text[ident.clone()];
    let method = src
        .method_body(&ident)
        .ok_or_else(|| RefactorError::new("Inline works for local variables inside a method"))?;
    let decls = local_declarations(src, method.open + 1..method.close);
    let decl = decls
        .iter()
        .filter(|d| d.name == name && d.name_pos <= ident.start)
        .max_by_key(|d| d.name_pos)
        .ok_or_else(|| {
            if method_params(src, method).iter().any(|(n, _)| n == name) {
                RefactorError::new(format!("Cannot inline parameter '{name}'"))
            } else {
                RefactorError::new(format!("'{name}' is not a local variable"))
            }
        })?;
    let init = decl
        .init
        .clone()
        .ok_or_else(|| RefactorError::new(format!("Variable '{name}' has no initializer")))?;
    let scope_block = src
        .enclosing_blocks(&(decl.name_pos..decl.name_pos))
        .into_iter()
        .next()
        .unwrap_or(method);
    let scope = decl.decl_end..scope_block.close;
    let usages = src.variable_usages(name, scope.clone());
    if usages.iter().any(|&p| src.is_assignment_at(p, name)) {
        return Err(RefactorError::new(format!(
            "Cannot inline '{name}': it is reassigned"
        )));
    }
    let init_text = &src.text[init.clone()];
    let compound = is_compound_expression(src, &init);
    let mut edits = Vec::new();
    for &pos in &usages {
        let replacement = if compound && usage_needs_parens(src, pos, name.len()) {
            format!("({init_text})")
        } else {
            init_text.to_owned()
        };
        edits.push(TextEdit::new(pos..pos + name.len(), replacement));
    }
    let line_start = src.line_start(decl.decl_start);
    let line_end = src.line_end_inclusive(decl.decl_end.saturating_sub(1).max(decl.decl_start));
    let owns_line = src.text[line_start..decl.decl_start].trim().is_empty()
        && src.text[decl.decl_end..line_end].trim().is_empty();
    let delete = if owns_line {
        line_start..line_end
    } else {
        let mut end = decl.decl_end;
        while end < src.bytes.len() && src.bytes[end] == b' ' {
            end += 1;
        }
        decl.decl_start..end
    };
    edits.push(TextEdit::new(delete.clone(), String::new()));
    let caret = usages.first().copied().unwrap_or(delete.start);
    Ok(Draft {
        edits,
        summary: format!(
            "Inlined variable '{name}' ({} usage{})",
            usages.len(),
            if usages.len() == 1 { "" } else { "s" }
        ),
        caret: Caret::At(caret),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const JAVA: &str = r#"package demo;

class App {
    private int base = 1;

    int compute(int a, int b) {
        int sum = a + b;
        System.out.println("Hello world");
        int doubled = sum * 2;
        System.out.println(doubled + base);
        return doubled;
    }

    static void util() {
        String s = "x";
        log(s);
        Builder.create().run();
    }
}
"#;

    const KOTLIN: &str = r#"package demo

class Calc {
    fun total(price: Int, qty: Int): Int {
        val net = price * qty
        println("net value")
        val gross = net + 10
        println(gross)
        return gross
    }
}
"#;

    fn req(text: &str, selection: Range<usize>, lang: SourceLanguageKind) -> RefactorRequest<'_> {
        RefactorRequest {
            text,
            selection,
            language: lang,
        }
    }

    fn sel(text: &str, needle: &str) -> Range<usize> {
        let start = text.find(needle).expect("needle present");
        start..start + needle.len()
    }

    fn caret(text: &str, needle: &str, offset: usize) -> Range<usize> {
        let p = text.find(needle).expect("needle present") + offset;
        p..p
    }

    fn java(kind: RefactorKind, selection: Range<usize>) -> RefactorResult<RefactorPlan> {
        plan_refactor(kind, &req(JAVA, selection, SourceLanguageKind::Java))
    }

    fn kotlin(kind: RefactorKind, selection: Range<usize>) -> RefactorResult<RefactorPlan> {
        plan_refactor(kind, &req(KOTLIN, selection, SourceLanguageKind::Kotlin))
    }

    fn assert_selects_name(plan: &RefactorPlan, name: &str, count: usize) {
        assert_eq!(plan.selections.len(), count, "{plan:#?}");
        for s in &plan.selections {
            assert_eq!(&plan.new_text[s.clone()], name);
        }
    }

    #[test]
    fn introduce_variable_from_selected_expression() {
        let plan = java(RefactorKind::IntroduceVariable, sel(JAVA, "a + b")).unwrap();
        assert!(
            plan.new_text
                .contains("        var value = a + b;\n        int sum = value;\n"),
            "{}",
            plan.new_text
        );
        assert_selects_name(&plan, "value", 2);
    }

    #[test]
    fn introduce_variable_from_literal_at_caret_suggests_name() {
        let plan = java(
            RefactorKind::IntroduceVariable,
            caret(JAVA, "\"Hello world\"", 3),
        )
        .unwrap();
        assert!(
            plan.new_text.contains(
                "        var helloWorld = \"Hello world\";\n        System.out.println(helloWorld);\n"
            ),
            "{}",
            plan.new_text
        );
    }

    #[test]
    fn introduce_variable_at_statement_start_merges_colliding_edits() {
        let plan = java(
            RefactorKind::IntroduceVariable,
            sel(JAVA, "Builder.create()"),
        )
        .unwrap();
        assert!(
            plan.new_text
                .contains("        var create1 = Builder.create();\n        create1.run();\n"),
            "{}",
            plan.new_text
        );
        for pair in plan.edits.windows(2) {
            assert!(pair[0].range.end < pair[1].range.start, "{:?}", plan.edits);
        }
    }

    #[test]
    fn introduce_variable_caret_on_call_takes_whole_chain() {
        let plan = java(RefactorKind::IntroduceVariable, caret(JAVA, "create()", 2)).unwrap();
        assert!(
            plan.new_text
                .contains("var create1 = Builder.create();\n        create1.run();")
        );
    }

    #[test]
    fn introduce_variable_replaces_pure_duplicates_only_after_statement() {
        let text = "class A {\n    int f(int x) {\n        int y = x * 2;\n        return x * 2 + y;\n    }\n}\n";
        let plan = plan_refactor(
            RefactorKind::IntroduceVariable,
            &req(text, sel(text, "x * 2"), SourceLanguageKind::Java),
        )
        .unwrap();
        assert!(
            plan.new_text.contains(
                "        var value = x * 2;\n        int y = value;\n        return value + y;"
            ),
            "{}",
            plan.new_text
        );
    }

    #[test]
    fn introduce_variable_ignores_comments_and_strings() {
        let text = "class A {\n    void f() {\n        // count\n        log(\"count\");\n        use(count);\n    }\n}\n";
        let plan = plan_refactor(
            RefactorKind::IntroduceVariable,
            &req(
                text,
                caret(text, "count);\n    }", 1),
                SourceLanguageKind::Java,
            ),
        )
        .unwrap();
        assert!(plan.new_text.contains("// count"));
        assert!(plan.new_text.contains("log(\"count\")"));
        assert!(
            plan.new_text.contains("var count1 = count;"),
            "{}",
            plan.new_text
        );
    }

    #[test]
    fn introduce_variable_outside_method_or_unsupported_language_fails() {
        let err = java(RefactorKind::IntroduceVariable, sel(JAVA, "1;")).unwrap_err();
        assert!(err.message().contains("method"), "{err}");
        let err = plan_refactor(
            RefactorKind::IntroduceVariable,
            &req("fn main() {}", 3..3, SourceLanguageKind::Rust),
        )
        .unwrap_err();
        assert!(err.message().contains("Java and Kotlin"));
    }

    #[test]
    fn introduce_constant_from_string_literal() {
        let plan = java(
            RefactorKind::IntroduceConstant,
            sel(JAVA, "\"Hello world\""),
        )
        .unwrap();
        assert!(
            plan.new_text.contains(
                "class App {\n    private static final String HELLO_WORLD = \"Hello world\";\n\n    private int base = 1;"
            ),
            "{}",
            plan.new_text
        );
        assert!(plan.new_text.contains("System.out.println(HELLO_WORLD);"));
        assert_selects_name(&plan, "HELLO_WORLD", 2);
    }

    #[test]
    fn introduce_constant_infers_numeric_type_and_typed_initializer() {
        let plan = java(RefactorKind::IntroduceConstant, sel(JAVA, "2")).unwrap();
        assert!(
            plan.new_text
                .contains("private static final int VALUE = 2;"),
            "{}",
            plan.new_text
        );
        assert!(plan.new_text.contains("int doubled = sum * VALUE;"));
        let plan = java(RefactorKind::IntroduceConstant, sel(JAVA, "a + b")).unwrap();
        assert!(
            plan.new_text
                .contains("private static final int VALUE = a + b;")
        );
    }

    #[test]
    fn introduce_constant_with_unknown_type_fails_in_java() {
        let err = java(RefactorKind::IntroduceConstant, sel(JAVA, "doubled + base")).unwrap_err();
        assert!(err.message().contains("Cannot infer"), "{err}");
    }

    #[test]
    fn introduce_field_in_java_and_kotlin() {
        let plan = java(RefactorKind::IntroduceField, sel(JAVA, "\"Hello world\"")).unwrap();
        assert!(
            plan.new_text
                .contains("    private String helloWorld = \"Hello world\";\n"),
            "{}",
            plan.new_text
        );
        let plan = kotlin(RefactorKind::IntroduceField, sel(KOTLIN, "\"net value\"")).unwrap();
        assert!(
            plan.new_text
                .contains("class Calc {\n    private val netValue = \"net value\"\n"),
            "{}",
            plan.new_text
        );
    }

    #[test]
    fn kotlin_constant_uses_const_only_in_objects() {
        let plan = kotlin(RefactorKind::IntroduceConstant, sel(KOTLIN, "10")).unwrap();
        assert!(
            plan.new_text.contains("    private val VALUE = 10\n"),
            "{}",
            plan.new_text
        );
        let text = "object Cfg {\n    fun f() {\n        g(\"a b\")\n    }\n}\n";
        let plan = plan_refactor(
            RefactorKind::IntroduceConstant,
            &req(text, sel(text, "\"a b\""), SourceLanguageKind::Kotlin),
        )
        .unwrap();
        assert!(
            plan.new_text.contains("private const val A_B = \"a b\""),
            "{}",
            plan.new_text
        );
    }

    #[test]
    fn extract_method_with_parameter_and_return_value() {
        let selection = sel(
            JAVA,
            "        int doubled = sum * 2;\n        System.out.println(doubled + base);\n",
        );
        let plan = java(RefactorKind::ExtractMethod, selection).unwrap();
        let expected_call = "        int sum = a + b;\n        System.out.println(\"Hello world\");\n        int doubled = extracted(sum);\n        return doubled;\n    }\n";
        assert!(plan.new_text.contains(expected_call), "{}", plan.new_text);
        let expected_method = "    }\n\n    private int extracted(int sum) {\n        int doubled = sum * 2;\n        System.out.println(doubled + base);\n        return doubled;\n    }\n\n    static void util()";
        assert!(plan.new_text.contains(expected_method), "{}", plan.new_text);
        assert_selects_name(&plan, "extracted", 2);
    }

    #[test]
    fn extract_method_from_static_method_is_static() {
        let plan = java(RefactorKind::ExtractMethod, sel(JAVA, "log(s);")).unwrap();
        assert!(
            plan.new_text
                .contains("private static void extracted(String s) {\n        log(s);\n    }"),
            "{}",
            plan.new_text
        );
        assert!(plan.new_text.contains("        extracted(s);\n"));
    }

    #[test]
    fn extract_method_rejects_return_partial_lines_and_modified_locals() {
        let err = java(RefactorKind::ExtractMethod, sel(JAVA, "return doubled;")).unwrap_err();
        assert!(err.message().contains("return"), "{err}");
        let err = java(RefactorKind::ExtractMethod, sel(JAVA, "sum * 2")).unwrap_err();
        assert!(err.message().contains("whole statements"), "{err}");
        let text = "class A {\n    void f() {\n        int n = 0;\n        n++;\n        use(n);\n    }\n}\n";
        let err = plan_refactor(
            RefactorKind::ExtractMethod,
            &req(text, sel(text, "n++;"), SourceLanguageKind::Java),
        )
        .unwrap_err();
        assert!(err.message().contains("modified"), "{err}");
    }

    #[test]
    fn extract_method_kotlin_with_typed_params() {
        let selection = sel(
            KOTLIN,
            "        val gross = net + 10\n        println(gross)\n",
        );
        let err = kotlin(RefactorKind::ExtractMethod, selection).unwrap_err();
        // `net` is declared without a type and initialised with an expression.
        assert!(err.message().contains("net"), "{err}");
        let selection = sel(
            KOTLIN,
            "        val net = price * qty\n        println(\"net value\")\n",
        );
        let plan = kotlin(RefactorKind::ExtractMethod, selection).unwrap_err();
        assert!(plan.message().contains("net"), "{plan}");
        let text = "class K {\n    fun f(a: Int) {\n        println(a)\n        println(a + 1)\n    }\n}\n";
        let plan = plan_refactor(
            RefactorKind::ExtractMethod,
            &req(
                text,
                sel(text, "        println(a)\n        println(a + 1)\n"),
                SourceLanguageKind::Kotlin,
            ),
        )
        .unwrap();
        assert!(
            plan.new_text.contains(
                "        extracted(a)\n    }\n\n    private fun extracted(a: Int) {\n        println(a)\n        println(a + 1)\n    }\n}"
            ),
            "{}",
            plan.new_text
        );
    }

    #[test]
    fn inline_variable_parenthesizes_compound_initializer() {
        let plan = java(RefactorKind::Inline, caret(JAVA, "sum * 2", 1)).unwrap();
        assert!(
            plan.new_text.contains(
                "    int compute(int a, int b) {\n        System.out.println(\"Hello world\");\n        int doubled = (a + b) * 2;\n"
            ),
            "{}",
            plan.new_text
        );
        let caret_pos = plan.selections[0].start;
        assert_eq!(&plan.new_text[caret_pos..caret_pos + 7], "(a + b)");
    }

    #[test]
    fn inline_variable_from_declaration_and_simple_initializer() {
        let plan = java(RefactorKind::Inline, caret(JAVA, "String s", 7)).unwrap();
        assert!(
            plan.new_text
                .contains("    static void util() {\n        log(\"x\");\n"),
            "{}",
            plan.new_text
        );
    }

    #[test]
    fn inline_rejects_reassigned_variables_and_parameters() {
        let text = "class A {\n    void f(int p) {\n        int n = 0;\n        n = 2;\n        use(n, p);\n    }\n}\n";
        let err = plan_refactor(
            RefactorKind::Inline,
            &req(text, caret(text, "use(n", 4), SourceLanguageKind::Java),
        )
        .unwrap_err();
        assert!(err.message().contains("reassigned"), "{err}");
        let err = plan_refactor(
            RefactorKind::Inline,
            &req(text, caret(text, "p);", 0), SourceLanguageKind::Java),
        )
        .unwrap_err();
        assert!(err.message().contains("parameter"), "{err}");
    }

    #[test]
    fn inline_kotlin_val() {
        let plan = kotlin(RefactorKind::Inline, caret(KOTLIN, "println(gross)", 9)).unwrap();
        assert!(
            plan.new_text.contains(
                "        println(\"net value\")\n        println(net + 10)\n        return net + 10\n"
            ),
            "{}",
            plan.new_text
        );
    }

    #[test]
    fn menu_lists_intellij_entries_with_platform_hints() {
        let request = req(JAVA, sel(JAVA, "a + b"), SourceLanguageKind::Java);
        let mac = refactor_menu(&request, Platform::MacOs);
        let titles: Vec<&str> = mac.iter().map(|i| i.title).collect();
        assert_eq!(
            titles,
            vec![
                "Rename...",
                "Change Signature...",
                "Introduce Variable...",
                "Introduce Constant...",
                "Introduce Field...",
                "Extract Method...",
                "Inline...",
            ]
        );
        assert_eq!(mac[2].shortcut, "Cmd+Alt+V");
        assert!(mac[2].is_enabled());
        assert!(!mac[1].is_enabled());
        assert!(!mac[5].is_enabled(), "partial line cannot be extracted");
        let linux = refactor_menu(&request, Platform::Linux);
        assert_eq!(linux[5].shortcut, "Ctrl+Alt+M");
    }

    #[test]
    fn suggests_names_like_intellij() {
        assert_eq!(suggest_name("user.getName()"), "name");
        assert_eq!(suggest_name("list.isEmpty()"), "empty");
        assert_eq!(suggest_name("new StringBuilder()"), "stringBuilder");
        assert_eq!(suggest_name("\"Hello world\""), "helloWorld");
        assert_eq!(suggest_name("42"), "value");
        assert_eq!(suggest_name("a.b.count"), "count");
        assert_eq!(to_upper_snake("helloWorld"), "HELLO_WORLD");
    }

    #[test]
    fn literal_types_cover_java_and_kotlin() {
        assert_eq!(literal_type("10L", Lang::Java), Some("long"));
        assert_eq!(literal_type("1.5f", Lang::Java), Some("float"));
        assert_eq!(literal_type("2.0", Lang::Kotlin), Some("Double"));
        assert_eq!(literal_type("0xFF", Lang::Java), Some("int"));
        assert_eq!(literal_type("'c'", Lang::Kotlin), Some("Char"));
        assert_eq!(literal_type("x + 1", Lang::Java), None);
    }
}
