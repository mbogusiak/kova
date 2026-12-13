//! Deterministic single-pass HTML / SVG scanner (highlighting and folding).

use std::ops::Range;

use kova_theme::SyntaxTokenKind;

use crate::error::SyntaxError;
use crate::folding::{FoldKind, FoldRange};
use crate::scanner::{
    LineIndex, RegionMarker, ScanBudget, ScannedDocument, SpanBuilder, finalize_folds,
    parse_region_keyword,
};

#[derive(Debug, Clone)]
struct HtmlTagFrame {
    name_lower: String,
    start_line: usize,
    open_end_byte: usize,
}

/// Scans HTML or SVG `source` into a [`ScannedDocument`].
///
/// Highlights tags, `<!DOCTYPE ...>` declarations, attributes, quoted/unquoted attribute
/// values, HTML character entities, and `<!-- ... -->` comments, and extracts folding ranges
/// for multi-line elements, multi-line self-closing tags, block comments, and region markers.
///
/// # Errors
///
/// Propagates cancellation or timeout errors from `budget`.
pub(crate) fn scan(
    source: &str,
    budget: &mut ScanBudget<'_>,
) -> Result<ScannedDocument, SyntaxError> {
    let lines = LineIndex::new(source);
    let mut scanner = HtmlScanner {
        source,
        bytes: source.as_bytes(),
        lines,
        spans: SpanBuilder::with_capacity(source.len() / 5 + 16),
        folds: Vec::new(),
        enclosing_ranges: Vec::new(),
        tag_stack: Vec::new(),
        region_stack: Vec::new(),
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

struct HtmlScanner<'a> {
    source: &'a str,
    bytes: &'a [u8],
    lines: LineIndex,
    spans: SpanBuilder,
    folds: Vec<FoldRange>,
    enclosing_ranges: Vec<Range<usize>>,
    tag_stack: Vec<HtmlTagFrame>,
    region_stack: Vec<(usize, usize)>,
}

impl HtmlScanner<'_> {
    fn scan_all(&mut self, budget: &mut ScanBudget<'_>) -> Result<(), SyntaxError> {
        let len = self.bytes.len();
        let mut pos = 0usize;

        while pos < len {
            budget.tick()?;
            if self.bytes[pos] == b'<' {
                if self.bytes[pos..].starts_with(b"<!--") {
                    pos = self.scan_comment(pos);
                } else if self.bytes[pos..].starts_with(b"<!") {
                    pos = self.scan_declaration(pos);
                } else if self.bytes[pos..].starts_with(b"</") {
                    pos = self.scan_closing_tag(pos);
                } else if self.bytes.get(pos + 1).is_some_and(u8::is_ascii_alphabetic) {
                    pos = self.scan_opening_tag(pos);
                } else {
                    pos += 1;
                }
            } else if self.bytes[pos] == b'&' {
                if let Some(ent_end) = scan_entity_end(self.bytes, pos, len) {
                    self.spans.push(pos, ent_end, SyntaxTokenKind::StringEscape);
                    pos = ent_end;
                } else {
                    pos += 1;
                }
            } else {
                pos += 1;
            }
        }
        Ok(())
    }

    fn scan_comment(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        let body_start = start + 4;
        let (body_end, end) =
            if let Some(rel_end) = find_subslice(&self.bytes[body_start..], b"-->") {
                let b_end = body_start + rel_end;
                (b_end, b_end + 3)
            } else {
                (len, len)
            };

        self.spans.push(start, end, SyntaxTokenKind::Comment);
        self.enclosing_ranges.push(start..end);

        let start_line = self.lines.line_at(start);
        let end_line = self.lines.line_at(end.saturating_sub(1));
        let body_text = &self.source[body_start..body_end];
        if !body_text.contains('\n') {
            match parse_region_keyword(body_text) {
                Some(RegionMarker::Start) => {
                    let line_end = self
                        .lines
                        .line_content_end(start_line, self.source)
                        .max(end);
                    self.region_stack.push((start_line, line_end));
                    return end;
                }
                Some(RegionMarker::End) => {
                    if let Some((reg_start_line, open_end)) = self.region_stack.pop()
                        && end_line > reg_start_line
                        && open_end < end
                    {
                        self.folds.push(FoldRange {
                            start_line: reg_start_line,
                            end_line,
                            collapsed_byte_range: open_end..end,
                            kind: FoldKind::Region,
                            default_collapsed: false,
                            placeholder: "...",
                        });
                    }
                    return end;
                }
                None => {}
            }
        }

        if end_line > start_line {
            self.folds.push(FoldRange {
                start_line,
                end_line,
                collapsed_byte_range: start..end,
                kind: FoldKind::Comment,
                default_collapsed: false,
                placeholder: "<!-- ... -->",
            });
        }
        end
    }

    fn scan_declaration(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        let mut pos = start + 2;
        while pos < len && (self.bytes[pos].is_ascii_alphanumeric() || self.bytes[pos] == b'-') {
            pos += 1;
        }
        self.spans.push(start, pos, SyntaxTokenKind::Keyword);

        while pos < len && self.bytes[pos] != b'>' {
            let b = self.bytes[pos];
            if matches!(b, b'"' | b'\'') {
                pos = self.scan_quoted_value(pos);
            } else if b.is_ascii_alphabetic() {
                let id_start = pos;
                while pos < len
                    && (self.bytes[pos].is_ascii_alphanumeric()
                        || matches!(self.bytes[pos], b'-' | b'_'))
                {
                    pos += 1;
                }
                self.spans.push(id_start, pos, SyntaxTokenKind::Type);
            } else {
                pos += 1;
            }
        }
        if pos < len && self.bytes[pos] == b'>' {
            self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
            pos += 1;
        }
        pos
    }

    fn scan_opening_tag(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        self.spans
            .push(start, start + 1, SyntaxTokenKind::Punctuation);

        let name_start = start + 1;
        let name_end = scan_tag_name_end(self.bytes, name_start);
        self.spans
            .push(name_start, name_end, SyntaxTokenKind::Keyword);
        let tag_name_lower = self.source[name_start..name_end].to_ascii_lowercase();

        let mut pos = name_end;
        let mut self_closing = false;

        while pos < len {
            let b = self.bytes[pos];
            if b.is_ascii_whitespace() {
                pos += 1;
                continue;
            }
            if self.bytes[pos..].starts_with(b"/>") {
                self.spans.push(pos, pos + 2, SyntaxTokenKind::Punctuation);
                pos += 2;
                self_closing = true;
                break;
            }
            if b == b'>' {
                self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
                pos += 1;
                break;
            }
            // Attribute name
            if is_attr_name_char(b) {
                pos = self.scan_attribute(pos);
                continue;
            }
            pos += 1;
        }

        let start_line = self.lines.line_at(start);
        let open_end_line = self.lines.line_at(pos.saturating_sub(1));
        let is_void = self_closing || is_html_void_element(&tag_name_lower);

        if is_void {
            self.enclosing_ranges.push(start..pos);
            if open_end_line > start_line {
                let line_end = self
                    .lines
                    .line_content_end(start_line, self.source)
                    .min(pos);
                if line_end < pos {
                    self.folds.push(FoldRange {
                        start_line,
                        end_line: open_end_line,
                        collapsed_byte_range: line_end..pos,
                        kind: FoldKind::Block,
                        default_collapsed: false,
                        placeholder: "...",
                    });
                }
            }
            return pos;
        }

        // For `<script>` and `<style>`, skip raw content until the matching closing tag
        // so `<` inside JS/CSS expressions does not corrupt the HTML tag stack.
        if matches!(tag_name_lower.as_str(), "script" | "style") {
            let content_start = pos;
            if let Some(close_rel) =
                find_closing_raw_tag(&self.source[content_start..], &tag_name_lower)
            {
                let close_start = content_start + close_rel;
                let close_end = self.scan_closing_tag_direct(close_start);
                let end_line = self.lines.line_at(close_end.saturating_sub(1));
                self.enclosing_ranges.push(start..close_end);
                if end_line > start_line && pos < close_end {
                    self.folds.push(FoldRange {
                        start_line,
                        end_line,
                        collapsed_byte_range: pos..close_end,
                        kind: FoldKind::Block,
                        default_collapsed: false,
                        placeholder: "...",
                    });
                }
                return close_end;
            }
            return len;
        }

        self.tag_stack.push(HtmlTagFrame {
            name_lower: tag_name_lower,
            start_line,
            open_end_byte: pos,
        });
        pos
    }

    fn scan_attribute(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        let mut pos = start;
        while pos < len && is_attr_name_char(self.bytes[pos]) {
            pos += 1;
        }
        self.spans.push(start, pos, SyntaxTokenKind::Property);

        while pos < len && self.bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < len && self.bytes[pos] == b'=' {
            self.spans.push(pos, pos + 1, SyntaxTokenKind::Operator);
            pos += 1;
            while pos < len && self.bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            if pos < len && matches!(self.bytes[pos], b'"' | b'\'') {
                pos = self.scan_quoted_value(pos);
            } else if pos < len && !matches!(self.bytes[pos], b'>' | b'/') {
                let val_start = pos;
                while pos < len
                    && !self.bytes[pos].is_ascii_whitespace()
                    && !matches!(self.bytes[pos], b'>' | b'"' | b'\'')
                {
                    pos += 1;
                }
                self.spans.push(val_start, pos, SyntaxTokenKind::String);
            }
        }
        pos
    }

    fn scan_closing_tag(&mut self, start: usize) -> usize {
        let close_end = self.scan_closing_tag_direct(start);
        let name_start = start + 2;
        let name_end = scan_tag_name_end(self.bytes, name_start);
        if name_end > name_start {
            let close_name = self.source[name_start..name_end].to_ascii_lowercase();
            if let Some(match_idx) = self
                .tag_stack
                .iter()
                .rposition(|frame| frame.name_lower == close_name)
            {
                let frame = self.tag_stack.remove(match_idx);
                self.tag_stack.truncate(match_idx);
                let end_line = self.lines.line_at(close_end.saturating_sub(1));
                self.enclosing_ranges.push(frame.open_end_byte..close_end);
                if end_line > frame.start_line && frame.open_end_byte < close_end {
                    self.folds.push(FoldRange {
                        start_line: frame.start_line,
                        end_line,
                        collapsed_byte_range: frame.open_end_byte..close_end,
                        kind: FoldKind::Block,
                        default_collapsed: false,
                        placeholder: "...",
                    });
                }
            }
        }
        close_end
    }

    fn scan_closing_tag_direct(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        self.spans
            .push(start, (start + 2).min(len), SyntaxTokenKind::Punctuation);
        let name_start = (start + 2).min(len);
        let name_end = scan_tag_name_end(self.bytes, name_start);
        if name_end > name_start {
            self.spans
                .push(name_start, name_end, SyntaxTokenKind::Keyword);
        }
        let mut pos = name_end;
        while pos < len && self.bytes[pos] != b'>' {
            pos += 1;
        }
        if pos < len && self.bytes[pos] == b'>' {
            self.spans.push(pos, pos + 1, SyntaxTokenKind::Punctuation);
            pos += 1;
        }
        pos
    }

    fn scan_quoted_value(&mut self, start: usize) -> usize {
        let len = self.bytes.len();
        let quote = self.bytes[start];
        let mut pos = start + 1;
        let mut seg_start = start;

        while pos < len {
            let b = self.bytes[pos];
            if b == quote {
                pos += 1;
                self.spans.push(seg_start, pos, SyntaxTokenKind::String);
                return pos;
            }
            if b == b'&'
                && let Some(ent_end) = scan_entity_end(self.bytes, pos, len)
            {
                self.spans.push(seg_start, pos, SyntaxTokenKind::String);
                self.spans.push(pos, ent_end, SyntaxTokenKind::StringEscape);
                pos = ent_end;
                seg_start = pos;
                continue;
            }
            pos += 1;
        }
        self.spans.push(seg_start, len, SyntaxTokenKind::String);
        len
    }
}

fn scan_tag_name_end(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    while pos < len {
        let b = bytes[pos];
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.') {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

const fn is_attr_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.' | b'@')
}

fn is_html_void_element(name_lower: &str) -> bool {
    matches!(
        name_lower,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_closing_raw_tag(text: &str, tag_lower: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let needle_len = 2 + tag_lower.len();
    let mut i = 0usize;
    while i + needle_len <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && text
                .get(i + 2..i + needle_len)
                .is_some_and(|s| s.eq_ignore_ascii_case(tag_lower))
            && bytes
                .get(i + needle_len)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn scan_entity_end(bytes: &[u8], start: usize, len: usize) -> Option<usize> {
    let mut pos = start + 1;
    if pos >= len {
        return None;
    }
    if bytes[pos] == b'#' {
        pos += 1;
        if pos < len && matches!(bytes[pos], b'x' | b'X') {
            pos += 1;
            let digits_start = pos;
            while pos < len && bytes[pos].is_ascii_hexdigit() && pos - digits_start <= 8 {
                pos += 1;
            }
            if pos > digits_start && pos < len && bytes[pos] == b';' {
                return Some(pos + 1);
            }
        } else {
            let digits_start = pos;
            while pos < len && bytes[pos].is_ascii_digit() && pos - digits_start <= 10 {
                pos += 1;
            }
            if pos > digits_start && pos < len && bytes[pos] == b';' {
                return Some(pos + 1);
            }
        }
        return None;
    }
    let name_start = pos;
    while pos < len && bytes[pos].is_ascii_alphanumeric() && pos - name_start <= 32 {
        pos += 1;
    }
    if pos > name_start && pos < len && bytes[pos] == b';' {
        Some(pos + 1)
    } else {
        None
    }
}
