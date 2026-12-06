//! Lightweight ANSI SGR & OSC parser for Mini-Herdr terminal/agent output (`KOVA-103`).
//!
//! Parses standard CSI SGR escape sequences (16-color, 256-color, 24-bit RGB, bold, dim,
//! italic, underline, reverse, and reset) while stripping OSC sequences (such as OSC 7501
//! Herdr status notifications) so raw escape bytes never leak into rendered output.

/// Named or numeric ANSI color extracted from SGR parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnsiColor {
    /// Standard 16-color ANSI palette index (`0..=15`).
    Indexed16(u8),
    /// Extended 256-color xterm palette index (`0..=255`).
    Indexed256(u8),
    /// 24-bit truecolor RGB triplet.
    Rgb(u8, u8, u8),
}

impl AnsiColor {
    /// Converts this ANSI color into a packed `0x00RRGGBB` RGB value for GPUI rendering.
    #[must_use]
    pub const fn to_rgb_u32(self) -> u32 {
        match self {
            Self::Indexed16(idx) => ansi_16_to_rgb(idx),
            Self::Indexed256(idx) => ansi_256_to_rgb(idx),
            Self::Rgb(r, g, b) => ((r as u32) << 16) | ((g as u32) << 8) | (b as u32),
        }
    }
}

/// Text attributes active on an [`AnsiSpan`].
#[allow(
    clippy::struct_excessive_bools,
    reason = "models four independent ANSI SGR boolean text attributes (bold, dim, italic, underline)"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct AnsiStyle {
    /// Foreground color override, if set.
    pub fg: Option<AnsiColor>,
    /// Background color override, if set.
    pub bg: Option<AnsiColor>,
    /// Bold / high-intensity weight.
    pub bold: bool,
    /// Dim / faint rendering.
    pub dim: bool,
    /// Italic text style.
    pub italic: bool,
    /// Underlined text decoration.
    pub underline: bool,
}

impl AnsiStyle {
    /// Resets all attributes to their default values.
    pub const fn reset(&mut self) {
        self.fg = None;
        self.bg = None;
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
    }
}

/// Contiguous run of text sharing a single [`AnsiStyle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnsiSpan {
    /// Rendered text content (escape sequences stripped).
    pub text: String,
    /// Active SGR style for this span.
    pub style: AnsiStyle,
}

/// One parsed output line containing styled spans plus a plain-text projection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AnsiLine {
    /// Styled spans composing this line.
    pub spans: Vec<AnsiSpan>,
    /// Plain text with all ANSI escape sequences removed.
    pub plain: String,
}

impl AnsiLine {
    fn push_text(&mut self, text: &str, style: AnsiStyle) {
        if text.is_empty() {
            return;
        }
        self.plain.push_str(text);
        if let Some(last) = self.spans.last_mut()
            && last.style == style
        {
            last.text.push_str(text);
            return;
        }
        self.spans.push(AnsiSpan {
            text: text.to_owned(),
            style,
        });
    }
}

/// Parses raw terminal/agent output into styled [`AnsiLine`] entries.
///
/// Handles `\r\n` and `\n` line endings, preserves active SGR styles across lines until
/// reset, and strips OSC sequences (such as OSC 7501 status reports) cleanly.
#[must_use]
pub fn parse_ansi_output(input: &str) -> Vec<AnsiLine> {
    if input.is_empty() {
        return Vec::new();
    }

    let mut lines = Vec::new();
    let mut current_line = AnsiLine::default();
    let mut style = AnsiStyle::default();
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut chunk_start = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\x1b' => {
                if chunk_start < i {
                    current_line.push_text(&input[chunk_start..i], style);
                }
                i = consume_escape_sequence(input, i, &mut style);
                chunk_start = i;
            }
            b'\n' => {
                let end = if i > chunk_start && bytes[i - 1] == b'\r' {
                    i - 1
                } else {
                    i
                };
                if chunk_start < end {
                    current_line.push_text(&input[chunk_start..end], style);
                }
                lines.push(std::mem::take(&mut current_line));
                i += 1;
                chunk_start = i;
            }
            b'\r' => {
                // Standalone CR followed by LF is handled on LF; otherwise flush before CR.
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 1;
                } else {
                    if chunk_start < i {
                        current_line.push_text(&input[chunk_start..i], style);
                    }
                    i += 1;
                    chunk_start = i;
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    if chunk_start < bytes.len() {
        current_line.push_text(&input[chunk_start..], style);
    }
    if !current_line.plain.is_empty() || !current_line.spans.is_empty() || lines.is_empty() {
        lines.push(current_line);
    }

    lines
}

/// Strips all ANSI CSI and OSC escape sequences from `input`, returning plain text.
#[must_use]
pub fn strip_ansi_codes(input: &str) -> String {
    let lines = parse_ansi_output(input);
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&line.plain);
    }
    out
}

fn consume_escape_sequence(input: &str, esc_idx: usize, style: &mut AnsiStyle) -> usize {
    let bytes = input.as_bytes();
    let next = esc_idx + 1;
    if next >= bytes.len() {
        return bytes.len();
    }

    match bytes[next] {
        b'[' => consume_csi(input, next + 1, style),
        b']' => consume_osc(bytes, next + 1),
        // Two-byte escape sequence (e.g., ESC =, ESC >, ESC c).
        _ => next + 1,
    }
}

fn consume_csi(input: &str, start: usize, style: &mut AnsiStyle) -> usize {
    let bytes = input.as_bytes();
    let mut idx = start;
    while idx < bytes.len() {
        let b = bytes[idx];
        // CSI final byte is in 0x40..=0x7E.
        if (0x40..=0x7E).contains(&b) {
            if b == b'm' {
                apply_sgr_params(&input[start..idx], style);
            }
            return idx + 1;
        }
        idx += 1;
    }
    bytes.len()
}

fn consume_osc(bytes: &[u8], start: usize) -> usize {
    let mut idx = start;
    while idx < bytes.len() {
        if bytes[idx] == 0x07 {
            return idx + 1;
        }
        if bytes[idx] == b'\x1b' && idx + 1 < bytes.len() && bytes[idx + 1] == b'\\' {
            return idx + 2;
        }
        idx += 1;
    }
    bytes.len()
}

fn apply_sgr_params(param_str: &str, style: &mut AnsiStyle) {
    if param_str.is_empty() {
        style.reset();
        return;
    }

    let params: Vec<u16> = param_str
        .split([';', ':'])
        .map(|part| part.parse::<u16>().unwrap_or(0))
        .collect();

    let mut idx = 0usize;
    while idx < params.len() {
        match params[idx] {
            0 => style.reset(),
            1 => style.bold = true,
            2 => style.dim = true,
            3 => style.italic = true,
            4 => style.underline = true,
            22 => {
                style.bold = false;
                style.dim = false;
            }
            23 => style.italic = false,
            24 => style.underline = false,
            30..=37 => {
                if let Ok(code) = u8::try_from(params[idx] - 30) {
                    style.fg = Some(AnsiColor::Indexed16(code));
                }
            }
            38 => {
                if let Some((color, consumed)) = parse_extended_color(&params[idx + 1..]) {
                    style.fg = Some(color);
                    idx += consumed;
                }
            }
            39 => style.fg = None,
            40..=47 => {
                if let Ok(code) = u8::try_from(params[idx] - 40) {
                    style.bg = Some(AnsiColor::Indexed16(code));
                }
            }
            48 => {
                if let Some((color, consumed)) = parse_extended_color(&params[idx + 1..]) {
                    style.bg = Some(color);
                    idx += consumed;
                }
            }
            49 => style.bg = None,
            90..=97 => {
                if let Ok(code) = u8::try_from(params[idx] - 90 + 8) {
                    style.fg = Some(AnsiColor::Indexed16(code));
                }
            }
            100..=107 => {
                if let Ok(code) = u8::try_from(params[idx] - 100 + 8) {
                    style.bg = Some(AnsiColor::Indexed16(code));
                }
            }
            _ => {}
        }
        idx += 1;
    }
}

fn parse_extended_color(rest: &[u16]) -> Option<(AnsiColor, usize)> {
    match *rest.first()? {
        5 => {
            let code = u8::try_from(*rest.get(1)?).ok()?;
            Some((AnsiColor::Indexed256(code), 2))
        }
        2 => {
            let r = u8::try_from(*rest.get(1)?).ok()?;
            let g = u8::try_from(*rest.get(2)?).ok()?;
            let b = u8::try_from(*rest.get(3)?).ok()?;
            Some((AnsiColor::Rgb(r, g, b), 4))
        }
        _ => None,
    }
}

const fn ansi_16_to_rgb(idx: u8) -> u32 {
    match idx {
        0 => 0x001E_2128,
        1 => 0x00E0_6C75,
        2 => 0x0098_C379,
        3 => 0x00E5_C07B,
        4 => 0x0061_AFEF,
        5 => 0x00C6_78DD,
        6 => 0x0056_B6C2,
        7 => 0x00AB_B2BF,
        8 => 0x005C_6370,
        9 => 0x00F4_7067,
        10 => 0x00B5_E890,
        11 => 0x00F2_CC60,
        12 => 0x0079_C0FF,
        13 => 0x00D2_A8FF,
        14 => 0x0076_E3EA,
        _ => 0x00EC_EFF4,
    }
}

const fn ansi_256_to_rgb(idx: u8) -> u32 {
    if idx < 16 {
        return ansi_16_to_rgb(idx);
    }
    if idx >= 232 {
        let gray = 8 + (idx - 232) * 10;
        return ((gray as u32) << 16) | ((gray as u32) << 8) | (gray as u32);
    }
    let cube = idx - 16;
    let r_idx = cube / 36;
    let g_idx = (cube % 36) / 6;
    let b_idx = cube % 6;
    let r = if r_idx == 0 { 0 } else { 55 + r_idx * 40 };
    let g = if g_idx == 0 { 0 } else { 55 + g_idx * 40 };
    let b = if b_idx == 0 { 0 } else { 55 + b_idx * 40 };
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_16_color_and_bold_sgr_sequences() {
        let lines = parse_ansi_output("\x1b[1;32mPASS\x1b[0m src/lib.rs:42");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].plain, "PASS src/lib.rs:42");
        assert_eq!(lines[0].spans.len(), 2);
        assert_eq!(lines[0].spans[0].text, "PASS");
        assert!(lines[0].spans[0].style.bold);
        assert_eq!(lines[0].spans[0].style.fg, Some(AnsiColor::Indexed16(2)));
        assert_eq!(lines[0].spans[1].text, " src/lib.rs:42");
        assert!(!lines[0].spans[1].style.bold);
        assert_eq!(lines[0].spans[1].style.fg, None);
    }

    #[test]
    fn parses_256_color_and_rgb_and_strips_osc_7501() {
        let input = "\x1b]7501;state=blocked;kind=permission\x07\x1b[38;5;208mwarn\x1b[38;2;10;20;30m rgb\x1b[0m";
        let lines = parse_ansi_output(input);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].plain, "warn rgb");
        assert_eq!(lines[0].spans[0].style.fg, Some(AnsiColor::Indexed256(208)));
        assert_eq!(lines[0].spans[1].style.fg, Some(AnsiColor::Rgb(10, 20, 30)));
    }

    #[test]
    fn preserves_multiline_style_and_handles_crlf() {
        let lines = parse_ansi_output("\x1b[31mline1\r\nline2\x1b[0m");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].plain, "line1");
        assert_eq!(lines[1].plain, "line2");
        assert_eq!(lines[0].spans[0].style.fg, Some(AnsiColor::Indexed16(1)));
        assert_eq!(lines[1].spans[0].style.fg, Some(AnsiColor::Indexed16(1)));
    }
}
