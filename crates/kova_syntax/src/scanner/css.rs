//! Deterministic single-pass CSS / SCSS / Sass / Less scanner (highlighting and folding).

use std::ops::Range;

use kova_theme::SyntaxTokenKind;

use crate::error::SyntaxError;
use crate::folding::{FoldKind, FoldRange};
use crate::scanner::{
    LineIndex, RegionMarker, ScanBudget, ScannedDocument, SpanBuilder, finalize_folds,
    parse_region_keyword,
};

/// Scans CSS, SCSS, Sass, or Less `source` into a [`ScannedDocument`].
///
/// Produces lexical highlighting for selectors, properties, CSS custom properties (`--var`),
/// SCSS variables (`$var`), values, `#hex` colors, numbers/units, strings, functions,
/// `@`-rules (`@media`, `@tailwind`, `@apply`, etc.), and `/* ... */` / `//` comments,
/// as well as folding ranges for multi-line `{ ... }` blocks, block comments, and regions.
///
/// # Errors
///
/// Propagates cancellation or timeout errors from `budget`.
pub(crate) fn scan(
    source: &str,
    budget: &mut ScanBudget<'_>,
) -> Result<ScannedDocument, SyntaxError> {
    let lines = LineIndex::new(source);
    let mut scanner = CssScanner {
        source,
        bytes: source.as_bytes(),
        lines,
        spans: SpanBuilder::with_capacity(source.len() / 4 + 16),
        folds: Vec::new(),
        enclosing_ranges: Vec::new(),
        braces: Vec::new(),
        region_stack: Vec::new(),
        in_value: false,
    };

    scanner.scan_all(budget)?;

    let total_lines = scanner.lines.line_count();
    let total_bytes = scanner.source.len();
    finalize_folds(&mut scanner.folds, total_lines, total_bytes);

    Ok(ScannedDocument {
        source_len: total_bytes,
        spans: scanner.spans.finish(source),
        folds: scanner.folds,
        structure: Vec::new(),
        enclosing_ranges: scanner.enclosing_ranges,
        diagnostics: Vec::new(),
    })
}

struct CssScanner<'a> {
    source: &'a str,
    bytes: &'a [u8],
    lines: LineIndex,
    spans: SpanBuilder,
    folds: Vec<FoldRange>,
    enclosing_ranges: Vec<Range<usize>>,
    braces: Vec<(usize, usize)>,
    region_stack: Vec<(usize, usize)>,
    in_value: bool,
}

impl CssScanner<'_> {
    #[allow(
        clippy::too_many_lines,
        reason = "single-pass CSS/SCSS lexer keeps token and brace/value state transitions together"
    )]
    fn scan_all(&mut self, budget: &mut ScanBudget<'_>) -> Result<(), SyntaxError> {
        let len = self.bytes.len();
        let mut pos = 0usize;

        while pos < len {
            budget.tick()?;
            let b = self.bytes[pos];

            if b.is_ascii_whitespace() {
                pos += 1;
                continue;
            }

            // Block comment `/* ... */`
            if self.bytes[pos..].starts_with(b"/*") {
                pos = self.scan_block_comment(pos);
                continue;
            }

            // Line comment `// ...` (SCSS / Less)
            if self.bytes[pos..].starts_with(b"//") {
                pos = self.scan_line_comment(pos);
                continue;
            }

            // String literals `"..."` or `'...'`
            if matches!(b, b'"' | b'\'') {
                pos = self.scan_string(pos);
                continue;
            }

            // Opening brace `{`
            if b == b'{' {
                let start_line = self.lines.line_at(pos);
                self.braces.push((pos, start_line));
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
                self.in_value = false;
                pos += 1;
                continue;
            }

            // Closing brace `}`
            if b == b'}' {
                if let Some((start, start_line)) = self.braces.pop() {
                    let end_line = self.lines.line_at(pos);
                    self.enclosing_ranges.push(start..pos + 1);
                    if end_line > start_line {
                        self.folds.push(FoldRange {
                            start_line,
                            end_line,
                            collapsed_byte_range: start..pos + 1,
                            kind: FoldKind::Block,
                            default_collapsed: false,
                            placeholder: "{...}",
                        });
                    }
                }
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
                self.in_value = false;
                pos += 1;
                continue;
            }

            // Semicolon `;` terminates a declaration or at-rule statement
            if b == b';' {
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
                self.in_value = false;
                pos += 1;
                continue;
            }

            // At-rules: `@media`, `@tailwind`, `@apply`, `@import`, `@keyframes`, etc.
            if b == b'@' {
                let end = scan_ident_end(self.bytes, pos + 1);
                if end > pos + 1 {
                    self.spans.push(pos, end, SyntaxTokenKind::Keyword);
                    pos = end;
                    continue;
                }
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
                pos += 1;
                continue;
            }

            // CSS custom property `--bg-dock`
            if self.bytes[pos..].starts_with(b"--") {
                let end = scan_ident_end(self.bytes, pos + 2);
                self.spans.push(pos, end, SyntaxTokenKind::Variable);
                pos = end;
                continue;
            }

            // SCSS variable `$primary`
            if b == b'$' {
                let end = scan_ident_end(self.bytes, pos + 1);
                if end > pos + 1 {
                    self.spans.push(pos, end, SyntaxTokenKind::Variable);
                    pos = end;
                    continue;
                }
            }

            // `!important` (or `!default`, `!optional` in SCSS)
            if b == b'!' {
                let end = scan_ident_end(self.bytes, pos + 1);
                if end > pos + 1 {
                    self.spans.push(pos, end, SyntaxTokenKind::KeywordControl);
                    pos = end;
                    continue;
                }
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Operator);
                pos += 1;
                continue;
            }

            // `#hex` color (in value position) or `#id` selector
            if b == b'#' {
                let end = scan_ident_end(self.bytes, pos + 1);
                if end > pos + 1 {
                    let kind = if self.in_value {
                        SyntaxTokenKind::Constant
                    } else {
                        SyntaxTokenKind::Type
                    };
                    self.spans.push(pos, end, kind);
                    pos = end;
                    continue;
                }
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
                pos += 1;
                continue;
            }

            // Class selector `.foo` (outside value) or decimal number `.5rem` (in value)
            if b == b'.' {
                if self.in_value && self.bytes.get(pos + 1).is_some_and(u8::is_ascii_digit) {
                    pos = self.scan_number(pos);
                    continue;
                }
                if !self.in_value {
                    let end = scan_ident_end(self.bytes, pos + 1);
                    if end > pos + 1 {
                        self.spans.push(pos, end, SyntaxTokenKind::Type);
                        pos = end;
                        continue;
                    }
                }
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
                pos += 1;
                continue;
            }

            // Colon `:` or `::` (property separator vs pseudo-class/pseudo-element)
            if b == b':' {
                if !self.in_value && self.is_pseudo_selector(pos) {
                    let prefix_len = if self.bytes.get(pos + 1) == Some(&b':') {
                        2
                    } else {
                        1
                    };
                    let end = scan_ident_end(self.bytes, pos + prefix_len);
                    if end > pos + prefix_len {
                        self.spans.push(pos, end, SyntaxTokenKind::Annotation);
                        pos = end;
                        continue;
                    }
                }
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
                if !self.braces.is_empty() {
                    self.in_value = true;
                }
                pos += 1;
                continue;
            }

            // Numeric literals and units (`16px`, `1.5rem`, `100%`, `-4px`)
            if b.is_ascii_digit()
                || (matches!(b, b'-' | b'+')
                    && self.in_value
                    && self.bytes.get(pos + 1).is_some_and(u8::is_ascii_digit))
            {
                pos = self.scan_number(pos);
                continue;
            }

            // Identifiers: properties, functions, selectors, or value keywords
            if is_ident_start(b) {
                pos = self.scan_identifier(pos);
                continue;
            }

            // Punctuation & combinators
            if matches!(b, b'(' | b')' | b'[' | b']' | b',') {
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
            } else if matches!(
                b,
                b'>' | b'+' | b'~' | b'*' | b'=' | b'&' | b'/' | b'|' | b'^'
            ) {
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Operator);
            }
            pos += 1;
        }

        Ok(())
    }

    fn scan_block_comment(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        let mut pos = start + 2;
        while pos + 1 < len && !self.bytes[pos..].starts_with(b"*/") {
            pos += 1;
        }
        let end = if pos + 1 < len { pos + 2 } else { len };
        self.spans.push(start, end, SyntaxTokenKind::Comment);
        self.enclosing_ranges.push(start..end);

        let start_line = self.lines.line_at(start);
        let end_line = self.lines.line_at(end.saturating_sub(1));
        if end_line > start_line {
            self.folds.push(FoldRange {
                start_line,
                end_line,
                collapsed_byte_range: start..end,
                kind: FoldKind::Comment,
                default_collapsed: false,
                placeholder: "/* ... */",
            });
        }
        end
    }

    fn scan_line_comment(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        let mut pos = start + 2;
        while pos < len && self.bytes[pos] != b'\n' {
            pos += 1;
        }
        let end = if pos > start && self.bytes[pos - 1] == b'\r' {
            pos - 1
        } else {
            pos
        };
        self.spans.push(start, end, SyntaxTokenKind::Comment);

        let body = &self.source[start + 2..end];
        let line = self.lines.line_at(start);
        match parse_region_keyword(body) {
            Some(RegionMarker::Start) => {
                let line_end = self.lines.line_content_end(line, self.source).max(end);
                self.region_stack.push((line, line_end));
            }
            Some(RegionMarker::End) => {
                if let Some((start_line, open_end)) = self.region_stack.pop()
                    && line > start_line
                    && open_end < end
                {
                    self.folds.push(FoldRange {
                        start_line,
                        end_line: line,
                        collapsed_byte_range: open_end..end,
                        kind: FoldKind::Region,
                        default_collapsed: false,
                        placeholder: "...",
                    });
                }
            }
            None => {}
        }
        pos
    }

    fn scan_string(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        let quote = self.bytes[start];
        let mut pos = start + 1;
        while pos < len {
            let b = self.bytes[pos];
            if b == b'\\' {
                pos = (pos + 2).min(len);
                continue;
            }
            if b == quote {
                pos += 1;
                break;
            }
            if b == b'\n' {
                break;
            }
            pos += 1;
        }
        self.spans.push(start, pos, SyntaxTokenKind::String);
        pos
    }

    fn scan_number(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        let mut pos = start;
        if matches!(self.bytes[pos], b'-' | b'+') {
            pos += 1;
        }
        while pos < len && self.bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos < len
            && self.bytes[pos] == b'.'
            && self.bytes.get(pos + 1).is_some_and(u8::is_ascii_digit)
        {
            pos += 1;
            while pos < len && self.bytes[pos].is_ascii_digit() {
                pos += 1;
            }
        }
        // Unit suffix (`px`, `rem`, `em`, `%`, `vh`, `vw`, `deg`, `ms`, `s`, `fr`, etc.)
        if pos < len && self.bytes[pos] == b'%' {
            pos += 1;
        } else {
            while pos < len && self.bytes[pos].is_ascii_alphabetic() {
                pos += 1;
            }
        }
        self.spans.push(start, pos, SyntaxTokenKind::Number);
        pos
    }

    fn scan_identifier(&mut self, start: usize) -> usize {
        let end = scan_ident_end(self.bytes, start);
        let next_byte = self.bytes.get(end).copied();

        if next_byte == Some(b'(') {
            self.spans.push(start, end, SyntaxTokenKind::Function);
            return end;
        }

        if self.in_value {
            self.spans.push(start, end, SyntaxTokenKind::Constant);
            return end;
        }

        // Inside `{ ... }`, determine whether this identifier is a CSS property declaration
        // (`color: red;`) or a nested selector (`div { ... }`).
        if !self.braces.is_empty() && self.is_property_declaration(end) {
            self.spans.push(start, end, SyntaxTokenKind::Property);
        } else {
            self.spans.push(start, end, SyntaxTokenKind::Keyword);
        }
        end
    }

    /// Returns `true` if the `:` at `colon_pos` starts a pseudo-class/pseudo-element
    /// (`:hover`, `::before`, `:root`) rather than a `property: value` separator.
    fn is_pseudo_selector(&self, colon_pos: usize) -> bool {
        if self.braces.is_empty() {
            return true;
        }
        if self.bytes.get(colon_pos + 1) == Some(&b':') {
            return true;
        }
        // Scan forward from `colon_pos + 1`: if `{` appears before `;` or `}`, it is a nested
        // selector like `&:hover { ... }`.
        let mut i = colon_pos + 1;
        let len = self.bytes.len();
        while i < len {
            match self.bytes[i] {
                b'{' => return true,
                b';' | b'}' => return false,
                b'"' | b'\'' => {
                    let q = self.bytes[i];
                    i += 1;
                    while i < len && self.bytes[i] != q {
                        if self.bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// Returns `true` when an identifier ending at `after_ident` is followed by `:` and a
    /// declaration value (no `{` before `;` or `}`).
    fn is_property_declaration(&self, after_ident: usize) -> bool {
        let len = self.bytes.len();
        let mut i = after_ident;
        while i < len && self.bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if self.bytes.get(i) != Some(&b':') || self.bytes.get(i + 1) == Some(&b':') {
            return false;
        }
        !self.is_pseudo_selector(i)
    }
}

const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'-'
}

fn scan_ident_end(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos < len {
        let b = bytes[pos];
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}
