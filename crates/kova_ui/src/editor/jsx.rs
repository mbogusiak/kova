//! Headless JSX / HTML tag UX helpers: auto-closing tags and linked open/close tag rename (`KOVA-130`).
//!
//! Pure string-based utilities with zero GPUI or async dependencies so every edge case can be
//! unit-tested deterministically.

use std::ops::Range;
use std::path::Path;

/// Maximum backward byte window scanned when looking for the opening `<` of a tag.
const MAX_OPEN_TAG_LOOKBACK: usize = 4096;

/// HTML void elements that must never be auto-closed with a separate `</tag>`.
const HTML_VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Byte ranges of a matched JSX/HTML opening and closing tag name pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsxTagPair {
    /// Tag name (for example `"Button"`, `"div"`, or `""` for JSX fragments `<>...</>`).
    pub tag_name: String,
    /// Byte range of the tag name inside the opening tag `<TagName ...>`.
    pub open_name_range: Range<usize>,
    /// Byte range of the tag name inside the matching closing tag `</TagName>`.
    pub close_name_range: Range<usize>,
}

/// Returns `true` when `path` is a JSX, TSX, or HTML file that should enable JSX tag helpers.
#[must_use]
pub fn supports_jsx_tags(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    ext.eq_ignore_ascii_case("tsx")
        || ext.eq_ignore_ascii_case("jsx")
        || ext.eq_ignore_ascii_case("html")
        || ext.eq_ignore_ascii_case("htm")
}

/// Returns `true` when `byte` is valid inside a JSX/HTML tag name (including dotted components
/// such as `Foo.Bar`, custom elements `my-el`, and XML namespaces `svg:path`).
#[must_use]
pub const fn is_jsx_tag_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':' | b'$')
}

const fn is_tag_name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$')
}

const fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

/// Returns `true` when `tag` is a standard HTML void element (case-insensitive).
#[must_use]
pub fn is_html_void_element(tag: &str) -> bool {
    HTML_VOID_ELEMENTS
        .iter()
        .any(|void_tag| void_tag.eq_ignore_ascii_case(tag))
}

/// Computes the closing tag to auto-insert after the user types `>` at `cursor_byte`.
///
/// Expects `source` to already contain the newly typed `>` immediately before `cursor_byte`
/// (`source[..cursor_byte]` ends with `'>'`). Returns `Some("</TagName>")` (or `Some("</>")`
/// for JSX fragments `<>`) when the opening tag is valid and not already closed, or `None` for:
/// - self-closing tags (`<Button />`),
/// - HTML void elements (`<input>`, `<br>`, `<img>`, `<hr>`, `<meta>`, `<link>`, ...),
/// - closing tags (`</Button>`), comments (`<!-- -->`), or arrow functions (`=>`),
/// - TypeScript generic type arguments (`Array<string>`, `useState<number>`),
/// - tags immediately followed by their matching closing tag (`<div>|</div>`).
#[must_use]
pub fn jsx_auto_close_tag(source: &str, cursor_byte: usize) -> Option<String> {
    if cursor_byte == 0 || cursor_byte > source.len() || !source.is_char_boundary(cursor_byte) {
        return None;
    }
    let bytes = source.as_bytes();
    if bytes[cursor_byte - 1] != b'>' {
        return None;
    }
    if cursor_byte >= 2 {
        let prev = bytes[cursor_byte - 2];
        if matches!(prev, b'/' | b'=' | b'-') {
            return None;
        }
    }

    let open_lt = find_opening_lt_backward(bytes, cursor_byte - 1)?;
    if open_lt > 0 && is_ident_byte(bytes[open_lt - 1]) {
        // Likely a TypeScript generic such as `useState<User>` or `Array<Item>`.
        return None;
    }

    let inner = &source[open_lt + 1..cursor_byte - 1];
    if inner.is_empty() {
        let closing = "</>";
        return (!source[cursor_byte..].starts_with(closing)).then(|| closing.to_owned());
    }

    let first = inner.as_bytes()[0];
    if !is_tag_name_start(first) {
        return None;
    }
    let name_len = inner
        .bytes()
        .take_while(|&b| is_jsx_tag_name_byte(b))
        .count();
    let tag_name = &inner[..name_len];
    let after_name = &inner[name_len..];
    if let Some(next) = after_name.bytes().next()
        && !next.is_ascii_whitespace()
    {
        // Reject generic parameter lists like `<T, U>` or comparisons like `<a+b>`.
        return None;
    }

    if is_html_void_element(tag_name) {
        return None;
    }

    let closing = format!("</{tag_name}>");
    if source[cursor_byte..].starts_with(&closing) {
        return None;
    }
    Some(closing)
}

/// Finds the matched opening and closing tag-name byte ranges when `cursor_byte` is inside
/// (or on the boundary of) either the opening `<TagName ...>` or closing `</TagName>` tag name.
///
/// Properly tracks nested tags of the same name (e.g. `<div><div></div></div>`) and skips
/// self-closing tags, HTML void elements, and attribute string literals.
#[must_use]
pub fn jsx_find_matching_tag_range(source: &str, cursor_byte: usize) -> Option<JsxTagPair> {
    if cursor_byte > source.len() || !source.is_char_boundary(cursor_byte) {
        return None;
    }
    let bytes = source.as_bytes();

    // Expand backward and forward across tag-name characters around `cursor_byte`.
    let mut name_start = cursor_byte;
    while name_start > 0 && is_jsx_tag_name_byte(bytes[name_start - 1]) {
        name_start -= 1;
    }
    let mut name_end = cursor_byte;
    while name_end < bytes.len() && is_jsx_tag_name_byte(bytes[name_end]) {
        name_end += 1;
    }

    // Case 1: cursor is inside an opening tag name `<TagName ...>` (or fragment `<>`).
    if name_start >= 1 && bytes[name_start - 1] == b'<' {
        let open_lt = name_start - 1;
        let open_tag = parse_open_tag_at(source, open_lt)?;
        if open_tag.self_closing || is_html_void_element(open_tag.name) {
            return None;
        }
        if cursor_byte < open_tag.name_range.start || cursor_byte > open_tag.name_range.end {
            return None;
        }
        let close_name_range =
            find_matching_close_forward(source, open_tag.gt_byte + 1, open_tag.name)?;
        return Some(JsxTagPair {
            tag_name: open_tag.name.to_owned(),
            open_name_range: open_tag.name_range,
            close_name_range,
        });
    }

    // Case 2: cursor is inside a closing tag name `</TagName>` (or fragment `</>`).
    if name_start >= 2 && bytes[name_start - 2] == b'<' && bytes[name_start - 1] == b'/' {
        let close_lt = name_start - 2;
        let close_tag = parse_close_tag_at(source, close_lt)?;
        if cursor_byte < close_tag.name_range.start || cursor_byte > close_tag.name_range.end {
            return None;
        }
        let open_name_range = find_matching_open_before(source, close_lt, close_tag.name)?;
        return Some(JsxTagPair {
            tag_name: close_tag.name.to_owned(),
            open_name_range,
            close_name_range: close_tag.name_range,
        });
    }

    None
}

struct ParsedOpenTag<'a> {
    name: &'a str,
    name_range: Range<usize>,
    gt_byte: usize,
    self_closing: bool,
}

struct ParsedCloseTag<'a> {
    name: &'a str,
    name_range: Range<usize>,
    gt_byte: usize,
}

fn find_opening_lt_backward(bytes: &[u8], gt_index: usize) -> Option<usize> {
    let min_idx = gt_index.saturating_sub(MAX_OPEN_TAG_LOOKBACK);
    let mut i = gt_index;
    let mut quote: Option<u8> = None;
    let mut brace_depth = 0usize;

    while i > min_idx {
        i -= 1;
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q && !is_escaped_backward(bytes, i) {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => {
                quote = Some(b);
            }
            b'}' => {
                brace_depth += 1;
            }
            b'{' => {
                if brace_depth == 0 {
                    return None;
                }
                brace_depth -= 1;
            }
            b'>' if brace_depth == 0 => return None,
            b'<' if brace_depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

fn is_escaped_backward(bytes: &[u8], pos: usize) -> bool {
    let mut backslashes = 0usize;
    let mut i = pos;
    while i > 0 && bytes[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    backslashes % 2 == 1
}

fn parse_open_tag_at(source: &str, lt_pos: usize) -> Option<ParsedOpenTag<'_>> {
    let bytes = source.as_bytes();
    if bytes.get(lt_pos) != Some(&b'<') {
        return None;
    }
    if lt_pos > 0 && is_ident_byte(bytes[lt_pos - 1]) {
        return None;
    }
    let name_start = lt_pos + 1;
    let next = *bytes.get(name_start)?;

    // Fragment `<>`.
    if next == b'>' {
        return Some(ParsedOpenTag {
            name: "",
            name_range: name_start..name_start,
            gt_byte: name_start,
            self_closing: false,
        });
    }

    if !is_tag_name_start(next) {
        return None;
    }
    let mut name_end = name_start;
    while name_end < bytes.len() && is_jsx_tag_name_byte(bytes[name_end]) {
        name_end += 1;
    }
    let after = *bytes.get(name_end)?;
    if after != b'>' && after != b'/' && !after.is_ascii_whitespace() {
        return None;
    }

    let gt_byte = find_tag_gt_forward(bytes, name_end)?;
    let self_closing = gt_byte > name_start && bytes[gt_byte - 1] == b'/';
    Some(ParsedOpenTag {
        name: &source[name_start..name_end],
        name_range: name_start..name_end,
        gt_byte,
        self_closing,
    })
}

fn parse_close_tag_at(source: &str, lt_pos: usize) -> Option<ParsedCloseTag<'_>> {
    let bytes = source.as_bytes();
    if bytes.get(lt_pos) != Some(&b'<') || bytes.get(lt_pos + 1) != Some(&b'/') {
        return None;
    }
    let name_start = lt_pos + 2;
    let mut name_end = name_start;
    if let Some(&first) = bytes.get(name_start)
        && first != b'>'
        && !first.is_ascii_whitespace()
    {
        if !is_tag_name_start(first) {
            return None;
        }
        while name_end < bytes.len() && is_jsx_tag_name_byte(bytes[name_end]) {
            name_end += 1;
        }
    }
    let mut cursor = name_end;
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    if bytes.get(cursor) != Some(&b'>') {
        return None;
    }
    Some(ParsedCloseTag {
        name: &source[name_start..name_end],
        name_range: name_start..name_end,
        gt_byte: cursor,
    })
}

fn find_tag_gt_forward(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    let mut brace_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = Some(b),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'>' if brace_depth == 0 => return Some(i),
            b'<' if brace_depth == 0 => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_matching_close_forward(
    source: &str,
    from_byte: usize,
    target_name: &str,
) -> Option<Range<usize>> {
    let bytes = source.as_bytes();
    let mut i = from_byte;
    let mut depth = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if let Some(close_tag) = parse_close_tag_at(source, i) {
            if close_tag.name == target_name {
                if depth == 0 {
                    return Some(close_tag.name_range);
                }
                depth -= 1;
            }
            i = close_tag.gt_byte + 1;
            continue;
        }
        if let Some(open_tag) = parse_open_tag_at(source, i) {
            if open_tag.name == target_name && !open_tag.self_closing {
                depth += 1;
            }
            i = open_tag.gt_byte + 1;
            continue;
        }
        i += 1;
    }
    None
}

fn find_matching_open_before(
    source: &str,
    close_lt: usize,
    target_name: &str,
) -> Option<Range<usize>> {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<Range<usize>> = Vec::new();

    while i < close_lt {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if let Some(close_tag) = parse_close_tag_at(source, i) {
            if close_tag.name == target_name {
                let _ = stack.pop();
            }
            i = close_tag.gt_byte + 1;
            continue;
        }
        if let Some(open_tag) = parse_open_tag_at(source, i) {
            if open_tag.name == target_name && !open_tag.self_closing {
                stack.push(open_tag.name_range);
            }
            i = open_tag.gt_byte + 1;
            continue;
        }
        i += 1;
    }
    stack.pop()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_jsx_tags_matches_expected_extensions() {
        assert!(supports_jsx_tags(Path::new("src/App.tsx")));
        assert!(supports_jsx_tags(Path::new("src/Card.jsx")));
        assert!(supports_jsx_tags(Path::new("index.html")));
        assert!(supports_jsx_tags(Path::new("index.HTM")));
        assert!(!supports_jsx_tags(Path::new("src/utils.ts")));
        assert!(!supports_jsx_tags(Path::new("src/main.rs")));
    }

    #[test]
    fn auto_close_component_and_html_tags() {
        assert_eq!(
            jsx_auto_close_tag("<Button>", 8),
            Some("</Button>".to_owned())
        );
        let with_props = r#"<Button variant="primary" onClick={() => 1}>"#;
        assert_eq!(
            jsx_auto_close_tag(with_props, with_props.len()),
            Some("</Button>".to_owned())
        );
        assert_eq!(jsx_auto_close_tag("<div>", 5), Some("</div>".to_owned()));
        assert_eq!(
            jsx_auto_close_tag("<Modal.Header>", 14),
            Some("</Modal.Header>".to_owned())
        );
    }

    #[test]
    fn auto_close_fragment() {
        assert_eq!(jsx_auto_close_tag("<>", 2), Some("</>".to_owned()));
        assert_eq!(jsx_auto_close_tag("<></>", 2), None);
    }

    #[test]
    fn auto_close_skips_void_self_closing_already_closed_and_generics() {
        assert_eq!(jsx_auto_close_tag("<input>", 7), None);
        assert_eq!(jsx_auto_close_tag("<br>", 4), None);
        assert_eq!(jsx_auto_close_tag("<img src=\"a.png\">", 17), None);
        assert_eq!(jsx_auto_close_tag("<hr>", 4), None);
        assert_eq!(jsx_auto_close_tag("<meta charset=\"utf-8\">", 22), None);
        assert_eq!(jsx_auto_close_tag("<link rel=\"stylesheet\">", 23), None);
        assert_eq!(jsx_auto_close_tag("<Button />", 10), None);
        assert_eq!(jsx_auto_close_tag("<div></div>", 5), None);
        assert_eq!(jsx_auto_close_tag("</div>", 6), None);
        assert_eq!(jsx_auto_close_tag("const f = () =>", 15), None);
        assert_eq!(jsx_auto_close_tag("useState<string>", 16), None);
        assert_eq!(jsx_auto_close_tag("Array<Item>", 11), None);
    }

    #[test]
    fn find_matching_tag_range_handles_nested_same_tags() {
        let src = "<div><div>inner</div></div>";
        // Outer `div`: 1..4 matches outer `</div>` at 23..26.
        let outer = jsx_find_matching_tag_range(src, 2).expect("outer div pair");
        assert_eq!(outer.tag_name, "div");
        assert_eq!(&src[outer.open_name_range.clone()], "div");
        assert_eq!(&src[outer.close_name_range.clone()], "div");
        assert_eq!(outer.open_name_range, 1..4);
        assert_eq!(outer.close_name_range, 23..26);

        // Inner `div`: 6..9 matches inner `</div>` at 17..20.
        let inner = jsx_find_matching_tag_range(src, 7).expect("inner div pair");
        assert_eq!(inner.open_name_range, 6..9);
        assert_eq!(inner.close_name_range, 17..20);

        // Cursor on closing tag also resolves back to matching opening tag.
        let from_outer_close = jsx_find_matching_tag_range(src, 24).expect("from outer close");
        assert_eq!(from_outer_close, outer);
        let from_inner_close = jsx_find_matching_tag_range(src, 18).expect("from inner close");
        assert_eq!(from_inner_close, inner);
    }

    #[test]
    fn find_matching_tag_range_skips_self_closing_and_void_children() {
        let src = "<Card><Card /><input /><span>ok</span></Card>";
        let pair = jsx_find_matching_tag_range(src, 1).expect("card pair");
        assert_eq!(pair.tag_name, "Card");
        assert_eq!(pair.open_name_range, 1..5);
        assert_eq!(pair.close_name_range, 40..44);
    }

    #[test]
    fn find_matching_tag_range_handles_fragments() {
        let src = "<><span>hi</span></>";
        let pair = jsx_find_matching_tag_range(src, 1).expect("fragment pair");
        assert_eq!(pair.tag_name, "");
        assert_eq!(pair.open_name_range, 1..1);
        assert_eq!(pair.close_name_range, 19..19);
    }
}
