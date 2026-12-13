//! Headless Prettier, `ESLint`, and Biome runner, CLI builder, and JSON output parser (`KOVA-129`).
//!
//! Invokes project- or monorepo-local `node_modules/.bin/{biome,prettier,eslint}` binaries with
//! an augmented `PATH` from [`kova_toolchain`] so `#!/usr/bin/env node` resolves even when
//! `Kova.app` is launched from Finder/Spotlight. Every invocation is bounded by a timeout and
//! degrades safely (never corrupting source files on syntax errors, missing binaries, or timeouts).

use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use kova_toolchain::{DiscoveredJsTool, JsProjectTools, NodeJsToolKind, discover_js_project_tools};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

/// Default per-invocation timeout for Prettier, `ESLint`, and Biome CLI calls (`KOVA-129`).
pub const DEFAULT_JS_TOOL_TIMEOUT: Duration = Duration::from_secs(5);

/// File extensions supported by Biome, Prettier, and `ESLint` integration (`KOVA-129`).
pub const JS_TOOL_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "js", "jsx", "mjs", "cjs", "json", "css", "scss", "html",
];

/// Returns `true` when `path` has a file extension handled by JS/TS formatters and linters.
#[must_use]
pub fn is_js_tool_supported_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            JS_TOOL_EXTENSIONS
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
}

/// Severity of a diagnostic reported by Biome or `ESLint` (`KOVA-129`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JsLintSeverity {
    /// Blocking lint or parse error.
    Error,
    /// Non-blocking lint warning.
    Warning,
    /// Informational or hint diagnostic.
    Info,
}

/// Normalized lint diagnostic parsed from Biome or `ESLint` JSON output (`KOVA-129`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsLintDiagnostic {
    /// Which tool produced this diagnostic.
    pub tool: NodeJsToolKind,
    /// 1-based start line.
    pub line: usize,
    /// 1-based start column (UTF-16 / character column).
    pub column: usize,
    /// Optional 1-based end line.
    pub end_line: Option<usize>,
    /// Optional 1-based end column.
    pub end_column: Option<usize>,
    /// Exact UTF-8 byte range when provided natively by the tool (e.g. Biome `location.span`).
    pub byte_range: Option<Range<usize>>,
    /// Normalized severity.
    pub severity: JsLintSeverity,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Optional rule identifier (`ESLint` `ruleId` or Biome `category`).
    pub rule_id: Option<String>,
    /// `true` when the tool reports an automatic fix is available for this diagnostic.
    pub fixable: bool,
}

/// Successful format output from Biome or Prettier (`KOVA-129`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsFormatResult {
    /// Which formatter produced `formatted_text`.
    pub tool: NodeJsToolKind,
    /// Formatted document contents.
    pub formatted_text: String,
}

/// Successful auto-fix output from Biome or `ESLint` (`KOVA-129`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsFixResult {
    /// Which linter produced `fixed_text`.
    pub tool: NodeJsToolKind,
    /// Auto-fixed document contents.
    pub fixed_text: String,
}

/// Builds CLI arguments for formatting via Biome (`biome format --stdin-file-path <path>`).
#[must_use]
pub fn biome_format_args(file_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("format"),
        OsString::from("--stdin-file-path"),
        file_path.as_os_str().to_os_string(),
    ]
}

/// Builds CLI arguments for formatting via Prettier (`prettier --stdin-filepath <path>`).
#[must_use]
pub fn prettier_format_args(file_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("--stdin-filepath"),
        file_path.as_os_str().to_os_string(),
    ]
}

/// Builds CLI arguments for linting via Biome (`biome lint --reporter=json --stdin-file-path <path>`).
#[must_use]
pub fn biome_lint_args(file_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("lint"),
        OsString::from("--reporter=json"),
        OsString::from("--stdin-file-path"),
        file_path.as_os_str().to_os_string(),
    ]
}

/// Builds CLI arguments for linting via `ESLint` (`eslint --format json --stdin --stdin-filename <path>`).
#[must_use]
pub fn eslint_lint_args(file_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("--format"),
        OsString::from("json"),
        OsString::from("--stdin"),
        OsString::from("--stdin-filename"),
        file_path.as_os_str().to_os_string(),
    ]
}

/// Builds CLI arguments for auto-fixing via Biome (`biome check --write --stdin-file-path <path>`).
#[must_use]
pub fn biome_fix_args(file_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("check"),
        OsString::from("--write"),
        OsString::from("--stdin-file-path"),
        file_path.as_os_str().to_os_string(),
    ]
}

/// Builds CLI arguments for auto-fixing via `ESLint`
/// (`eslint --fix-dry-run --format json --stdin --stdin-filename <path>`).
#[must_use]
pub fn eslint_fix_args(file_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("--fix-dry-run"),
        OsString::from("--format"),
        OsString::from("json"),
        OsString::from("--stdin"),
        OsString::from("--stdin-filename"),
        file_path.as_os_str().to_os_string(),
    ]
}

/// Formats `source_text` using project-local Biome (preferred) or Prettier fallback (`KOVA-129`).
///
/// Returns `None` when the file extension is unsupported, no local formatter is configured,
/// the formatter reports a syntax/CLI error, or the 5-second timeout expires. Callers must keep
/// the original file contents whenever `None` is returned.
pub async fn format_js_document(
    project_root: Option<&Path>,
    file_path: &Path,
    source_text: &str,
) -> Option<JsFormatResult> {
    if !is_js_tool_supported_path(file_path) {
        return None;
    }
    let root = resolve_discovery_root(project_root, file_path)?;
    let tools = discover_js_project_tools(&root);
    format_js_document_with_tools(&tools, file_path, source_text, DEFAULT_JS_TOOL_TIMEOUT).await
}

/// Deterministic variant of [`format_js_document`] accepting pre-discovered [`JsProjectTools`]
/// and an explicit timeout (`KOVA-129`).
pub async fn format_js_document_with_tools(
    tools: &JsProjectTools,
    file_path: &Path,
    source_text: &str,
    timeout: Duration,
) -> Option<JsFormatResult> {
    if !is_js_tool_supported_path(file_path) {
        return None;
    }

    if let Some(biome) = tools.biome.as_ref() {
        let args = biome_format_args(file_path);
        if let Some(formatted) = run_formatter(biome, &args, source_text, timeout).await {
            return Some(JsFormatResult {
                tool: NodeJsToolKind::Biome,
                formatted_text: formatted,
            });
        }
    }

    if let Some(prettier) = tools.prettier.as_ref() {
        let args = prettier_format_args(file_path);
        if let Some(formatted) = run_formatter(prettier, &args, source_text, timeout).await {
            return Some(JsFormatResult {
                tool: NodeJsToolKind::Prettier,
                formatted_text: formatted,
            });
        }
    }

    None
}

/// Runs project-local Biome (preferred) or `ESLint` on `source_text` and returns normalized lint
/// diagnostics (`KOVA-129`).
pub async fn lint_js_document(
    project_root: Option<&Path>,
    file_path: &Path,
    source_text: &str,
) -> Vec<JsLintDiagnostic> {
    if !is_js_tool_supported_path(file_path) {
        return Vec::new();
    }
    let Some(root) = resolve_discovery_root(project_root, file_path) else {
        return Vec::new();
    };
    let tools = discover_js_project_tools(&root);
    lint_js_document_with_tools(&tools, file_path, source_text, DEFAULT_JS_TOOL_TIMEOUT).await
}

/// Deterministic variant of [`lint_js_document`] accepting pre-discovered [`JsProjectTools`]
/// and an explicit timeout (`KOVA-129`).
pub async fn lint_js_document_with_tools(
    tools: &JsProjectTools,
    file_path: &Path,
    source_text: &str,
    timeout: Duration,
) -> Vec<JsLintDiagnostic> {
    if !is_js_tool_supported_path(file_path) {
        return Vec::new();
    }

    if let Some(biome) = tools.biome.as_ref() {
        let args = biome_lint_args(file_path);
        if let Some(output) = run_tool_with_stdin(biome, &args, source_text, timeout).await {
            return parse_biome_json(source_text, &output.stdout);
        }
        return Vec::new();
    }

    if let Some(eslint) = tools.eslint.as_ref() {
        let args = eslint_lint_args(file_path);
        if let Some(output) = run_tool_with_stdin(eslint, &args, source_text, timeout).await {
            return parse_eslint_json(&output.stdout);
        }
    }

    Vec::new()
}

/// Applies automatic lint fixes using project-local Biome (`biome check --write`) or `ESLint`
/// (`eslint --fix-dry-run --format json`) (`KOVA-129`).
///
/// Returns `None` when no linter is configured, no auto-fix changes the document, or the tool
/// fails/times out.
pub async fn fix_js_document(
    project_root: Option<&Path>,
    file_path: &Path,
    source_text: &str,
) -> Option<JsFixResult> {
    if !is_js_tool_supported_path(file_path) {
        return None;
    }
    let root = resolve_discovery_root(project_root, file_path)?;
    let tools = discover_js_project_tools(&root);
    fix_js_document_with_tools(&tools, file_path, source_text, DEFAULT_JS_TOOL_TIMEOUT).await
}

/// Deterministic variant of [`fix_js_document`] accepting pre-discovered [`JsProjectTools`]
/// and an explicit timeout (`KOVA-129`).
pub async fn fix_js_document_with_tools(
    tools: &JsProjectTools,
    file_path: &Path,
    source_text: &str,
    timeout: Duration,
) -> Option<JsFixResult> {
    if !is_js_tool_supported_path(file_path) {
        return None;
    }

    if let Some(biome) = tools.biome.as_ref() {
        let args = biome_fix_args(file_path);
        if let Some(output) = run_tool_with_stdin(biome, &args, source_text, timeout).await {
            // Biome exits 0 when clean or 1 when unfixable diagnostics remain while still
            // writing the auto-fixed source to stdout. On parse errors stdout is empty.
            let ok_code = output
                .status
                .code()
                .is_some_and(|code| code == 0 || code == 1);
            if ok_code
                && let Ok(fixed) = String::from_utf8(output.stdout)
                && !fixed.is_empty()
                && fixed != source_text
            {
                return Some(JsFixResult {
                    tool: NodeJsToolKind::Biome,
                    fixed_text: fixed,
                });
            }
        }
    }

    if let Some(eslint) = tools.eslint.as_ref() {
        let args = eslint_fix_args(file_path);
        if let Some(output) = run_tool_with_stdin(eslint, &args, source_text, timeout).await
            && let Some(fixed) = parse_eslint_fix_output(&output.stdout)
            && fixed != source_text
        {
            return Some(JsFixResult {
                tool: NodeJsToolKind::Eslint,
                fixed_text: fixed,
            });
        }
    }

    None
}

/// Parses `ESLint` `--format json` stdout into normalized [`JsLintDiagnostic`] entries (`KOVA-129`).
#[must_use]
pub fn parse_eslint_json(stdout: &[u8]) -> Vec<JsLintDiagnostic> {
    let Ok(files) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return Vec::new();
    };
    let Some(files) = files.as_array() else {
        return Vec::new();
    };
    files
        .iter()
        .filter_map(serde_json::Value::as_object)
        .filter_map(|file| file.get("messages").and_then(serde_json::Value::as_array))
        .flat_map(|messages| messages.iter())
        .filter_map(serde_json::Value::as_object)
        .map(|message| {
            let line = message
                .get("line")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(1)
                .max(1);
            let column = message
                .get("column")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(1)
                .max(1);
            let end_line = message
                .get("endLine")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .map(|value| value.max(1));
            let end_column = message
                .get("endColumn")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .map(|value| value.max(1));
            let severity = match message
                .get("severity")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1)
            {
                2 => JsLintSeverity::Error,
                1 => JsLintSeverity::Warning,
                _ => JsLintSeverity::Info,
            };
            let rule_id = message
                .get("ruleId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let text = message
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("ESLint diagnostic")
                .to_owned();
            let fixable = message.get("fix").is_some_and(|value| !value.is_null());

            JsLintDiagnostic {
                tool: NodeJsToolKind::Eslint,
                line,
                column,
                end_line,
                end_column,
                byte_range: None,
                severity,
                message: text,
                rule_id,
                fixable,
            }
        })
        .collect()
}

/// Extracts the `"output"` field produced by `eslint --fix-dry-run --format json` (`KOVA-129`).
#[must_use]
pub fn parse_eslint_fix_output(stdout: &[u8]) -> Option<String> {
    let files = serde_json::from_slice::<serde_json::Value>(stdout).ok()?;
    let array = files.as_array()?;
    array
        .iter()
        .find_map(|file| file.as_object()?.get("output")?.as_str().map(str::to_owned))
}

/// Parses Biome `--reporter=json` stdout into normalized [`JsLintDiagnostic`] entries (`KOVA-129`).
#[must_use]
pub fn parse_biome_json(source_text: &str, stdout: &[u8]) -> Vec<JsLintDiagnostic> {
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return Vec::new();
    };
    let Some(diagnostics) = root
        .as_object()
        .and_then(|object| object.get("diagnostics"))
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };

    diagnostics
        .iter()
        .filter_map(serde_json::Value::as_object)
        .map(|entry| {
            let severity = match entry
                .get("severity")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("warning")
                .to_ascii_lowercase()
                .as_str()
            {
                "error" | "fatal" => JsLintSeverity::Error,
                "warning" => JsLintSeverity::Warning,
                _ => JsLintSeverity::Info,
            };

            let rule_id = entry
                .get("category")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);

            let message = extract_biome_message(entry);

            let span = entry
                .get("location")
                .and_then(serde_json::Value::as_object)
                .and_then(|loc| loc.get("span"))
                .and_then(serde_json::Value::as_array)
                .and_then(|arr| {
                    let start = arr
                        .first()?
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok())?;
                    let end = arr.get(1)?.as_u64().and_then(|v| usize::try_from(v).ok())?;
                    let start = clamp_char_boundary(source_text, start);
                    let end = clamp_char_boundary(source_text, end).max(start);
                    Some(start..end)
                });

            let (line, column, end_line, end_column) = if let Some(ref range) = span {
                let (start_line, start_col) = byte_offset_to_line_col(source_text, range.start);
                let (stop_line, stop_col) = byte_offset_to_line_col(source_text, range.end);
                (start_line, start_col, Some(stop_line), Some(stop_col))
            } else {
                (1, 1, None, None)
            };

            let fixable = entry
                .get("tags")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|tags| {
                    tags.iter()
                        .filter_map(serde_json::Value::as_str)
                        .any(|tag| tag.eq_ignore_ascii_case("fixable"))
                });

            JsLintDiagnostic {
                tool: NodeJsToolKind::Biome,
                line,
                column,
                end_line,
                end_column,
                byte_range: span,
                severity,
                message,
                rule_id,
                fixable,
            }
        })
        .collect()
}

fn extract_biome_message(entry: &serde_json::Map<String, serde_json::Value>) -> String {
    if let Some(description) = entry
        .get("description")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        return description.to_owned();
    }
    if let Some(parts) = entry.get("message").and_then(serde_json::Value::as_array) {
        let joined: String = parts
            .iter()
            .filter_map(serde_json::Value::as_object)
            .filter_map(|node| node.get("content").and_then(serde_json::Value::as_str))
            .collect();
        if !joined.trim().is_empty() {
            return joined;
        }
    }
    if let Some(text) = entry
        .get("message")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        return text.to_owned();
    }
    "Biome diagnostic".to_owned()
}

fn clamp_char_boundary(text: &str, byte: usize) -> usize {
    let mut index = byte.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn byte_offset_to_line_col(text: &str, byte: usize) -> (usize, usize) {
    let clamped = clamp_char_boundary(text, byte);
    let prefix = &text[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let col = prefix[line_start..].encode_utf16().count() + 1;
    (line, col)
}

fn resolve_discovery_root(project_root: Option<&Path>, file_path: &Path) -> Option<PathBuf> {
    if let Some(root) = project_root {
        return Some(root.to_path_buf());
    }
    file_path.parent().map(Path::to_path_buf)
}

struct ToolOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
}

async fn run_formatter(
    tool: &DiscoveredJsTool,
    args: &[OsString],
    source_text: &str,
    timeout: Duration,
) -> Option<String> {
    let output = run_tool_with_stdin(tool, args, source_text, timeout).await?;
    if !output.status.success() {
        return None;
    }
    let formatted = String::from_utf8(output.stdout).ok()?;
    if !source_text.is_empty() && formatted.is_empty() {
        return None;
    }
    Some(formatted)
}

async fn run_tool_with_stdin(
    tool: &DiscoveredJsTool,
    args: &[OsString],
    stdin_text: &str,
    timeout: Duration,
) -> Option<ToolOutput> {
    let mut cmd = Command::new(&tool.binary);
    cmd.args(args)
        .current_dir(&tool.config_dir)
        .env("PATH", &tool.augmented_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        // Ignore write errors caused by a child that exited immediately (e.g. unsupported file);
        // `wait_with_output` still collects its exit status and stdout cleanly.
        drop(stdin.write_all(stdin_text.as_bytes()).await);
        drop(stdin.shutdown().await);
    }

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    Some(ToolOutput {
        status: output.status,
        stdout: output.stdout,
    })
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert deterministic JS tool CLI building, JSON parsing, and fake-binary execution"
)]
mod tests {
    use super::*;

    #[test]
    fn supported_extensions_match_spec() {
        for valid in [
            "app.ts",
            "App.tsx",
            "index.js",
            "Button.jsx",
            "config.mjs",
            "legacy.cjs",
            "package.json",
            "styles.css",
            "theme.scss",
            "index.html",
            "UPPER.TSX",
        ] {
            assert!(
                is_js_tool_supported_path(Path::new(valid)),
                "expected {valid} to be supported"
            );
        }

        for unsupported in ["Main.java", "lib.rs", "main.dart", "README.md", "Makefile"] {
            assert!(
                !is_js_tool_supported_path(Path::new(unsupported)),
                "expected {unsupported} to be unsupported"
            );
        }
    }

    #[test]
    fn builds_expected_cli_args_for_biome_prettier_and_eslint() {
        let path = Path::new("/workspace/src/App.tsx");

        assert_eq!(
            biome_format_args(path),
            vec![
                OsString::from("format"),
                OsString::from("--stdin-file-path"),
                OsString::from("/workspace/src/App.tsx"),
            ]
        );
        assert_eq!(
            prettier_format_args(path),
            vec![
                OsString::from("--stdin-filepath"),
                OsString::from("/workspace/src/App.tsx"),
            ]
        );
        assert_eq!(
            biome_lint_args(path),
            vec![
                OsString::from("lint"),
                OsString::from("--reporter=json"),
                OsString::from("--stdin-file-path"),
                OsString::from("/workspace/src/App.tsx"),
            ]
        );
        assert_eq!(
            eslint_lint_args(path),
            vec![
                OsString::from("--format"),
                OsString::from("json"),
                OsString::from("--stdin"),
                OsString::from("--stdin-filename"),
                OsString::from("/workspace/src/App.tsx"),
            ]
        );
        assert_eq!(
            biome_fix_args(path),
            vec![
                OsString::from("check"),
                OsString::from("--write"),
                OsString::from("--stdin-file-path"),
                OsString::from("/workspace/src/App.tsx"),
            ]
        );
        assert_eq!(
            eslint_fix_args(path),
            vec![
                OsString::from("--fix-dry-run"),
                OsString::from("--format"),
                OsString::from("json"),
                OsString::from("--stdin"),
                OsString::from("--stdin-filename"),
                OsString::from("/workspace/src/App.tsx"),
            ]
        );
    }

    #[test]
    fn parses_eslint_json_errors_warnings_rule_ids_fix_and_dry_run_output() {
        let json = br#"[
            {
                "filePath": "/workspace/src/App.tsx",
                "messages": [
                    {
                        "ruleId": "no-console",
                        "severity": 2,
                        "message": "Unexpected console statement.",
                        "line": 3,
                        "column": 5,
                        "endLine": 3,
                        "endColumn": 16
                    },
                    {
                        "ruleId": "semi",
                        "severity": 1,
                        "message": "Missing semicolon.",
                        "line": 4,
                        "column": 18,
                        "fix": { "range": [45, 45], "text": ";" }
                    }
                ],
                "output": "const x = 1;\n"
            }
        ]"#;

        let diagnostics = parse_eslint_json(json);
        assert_eq!(diagnostics.len(), 2);

        assert_eq!(diagnostics[0].tool, NodeJsToolKind::Eslint);
        assert_eq!(diagnostics[0].severity, JsLintSeverity::Error);
        assert_eq!(diagnostics[0].rule_id.as_deref(), Some("no-console"));
        assert_eq!(diagnostics[0].line, 3);
        assert_eq!(diagnostics[0].column, 5);
        assert_eq!(diagnostics[0].end_line, Some(3));
        assert_eq!(diagnostics[0].end_column, Some(16));
        assert!(!diagnostics[0].fixable);

        assert_eq!(diagnostics[1].severity, JsLintSeverity::Warning);
        assert_eq!(diagnostics[1].rule_id.as_deref(), Some("semi"));
        assert_eq!(diagnostics[1].line, 4);
        assert_eq!(diagnostics[1].column, 18);
        assert!(diagnostics[1].fixable);

        assert_eq!(
            parse_eslint_fix_output(json).as_deref(),
            Some("const x = 1;\n")
        );
    }

    #[test]
    fn parses_biome_json_with_spans_severities_and_message_fallback() {
        let source = "const a = 1;\ndebugger;\nconst b = '🚀';\n";
        let debugger_start = source.find("debugger").expect("debugger offset");
        let debugger_end = debugger_start + "debugger".len();
        let b_start = source.find("const b").expect("b offset");
        let b_end = b_start + "const b".len();

        let json = format!(
            r#"{{
                "diagnostics": [
                    {{
                        "category": "lint/suspicious/noDebugger",
                        "severity": "error",
                        "description": "This is an unexpected use of the debugger statement.",
                        "location": {{ "span": [{debugger_start}, {debugger_end}] }},
                        "tags": ["fixable"]
                    }},
                    {{
                        "category": "lint/correctness/noUnusedVariables",
                        "severity": "warning",
                        "description": "",
                        "message": [
                            {{ "elements": [], "content": "This variable " }},
                            {{ "elements": ["Emphasis"], "content": "b" }},
                            {{ "elements": [], "content": " is unused." }}
                        ],
                        "location": {{ "span": [{b_start}, {b_end}] }},
                        "tags": []
                    }}
                ]
            }}"#
        );

        let diagnostics = parse_biome_json(source, json.as_bytes());
        assert_eq!(diagnostics.len(), 2);

        assert_eq!(diagnostics[0].tool, NodeJsToolKind::Biome);
        assert_eq!(diagnostics[0].severity, JsLintSeverity::Error);
        assert_eq!(
            diagnostics[0].rule_id.as_deref(),
            Some("lint/suspicious/noDebugger")
        );
        assert_eq!(diagnostics[0].line, 2);
        assert_eq!(diagnostics[0].column, 1);
        assert_eq!(diagnostics[0].end_line, Some(2));
        assert_eq!(diagnostics[0].end_column, Some(9));
        assert_eq!(
            diagnostics[0].byte_range,
            Some(debugger_start..debugger_end)
        );
        assert!(diagnostics[0].fixable);

        assert_eq!(diagnostics[1].severity, JsLintSeverity::Warning);
        assert_eq!(diagnostics[1].message, "This variable b is unused.");
        assert_eq!(diagnostics[1].line, 3);
        assert_eq!(diagnostics[1].column, 1);
        assert!(!diagnostics[1].fixable);
    }

    #[cfg(unix)]
    mod unix_runner_tests {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        fn fake_tool(root: &Path, kind: NodeJsToolKind, script: &str) -> DiscoveredJsTool {
            let bin = root.join("node_modules/.bin").join(kind.binary_name());
            fs::create_dir_all(bin.parent().expect("bin parent")).expect("mkdir");
            fs::write(&bin, script).expect("write script");
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("chmod");
            let config_path = root.join("config.json");
            fs::write(&config_path, "{}").expect("write config");
            DiscoveredJsTool {
                kind,
                binary: bin,
                config_path,
                config_dir: root.to_path_buf(),
                augmented_path: std::env::var_os("PATH")
                    .unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
            }
        }

        #[tokio::test]
        async fn format_prefers_biome_and_falls_back_to_prettier_on_biome_error() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let file = tmp.path().join("src/App.tsx");

            // 1) Both Biome and Prettier succeed -> Biome wins
            let tools = JsProjectTools {
                biome: Some(fake_tool(
                    tmp.path(),
                    NodeJsToolKind::Biome,
                    "#!/bin/sh\ncat >/dev/null\nprintf 'biome-formatted\\n'\n",
                )),
                prettier: Some(fake_tool(
                    tmp.path(),
                    NodeJsToolKind::Prettier,
                    "#!/bin/sh\ncat >/dev/null\nprintf 'prettier-formatted\\n'\n",
                )),
                eslint: None,
            };
            let res =
                format_js_document_with_tools(&tools, &file, "const x=1", Duration::from_secs(2))
                    .await
                    .expect("formatted");
            assert_eq!(res.tool, NodeJsToolKind::Biome);
            assert_eq!(res.formatted_text, "biome-formatted\n");

            // 2) Biome fails (e.g. unsupported .scss) -> falls back to Prettier
            let tools_fallback = JsProjectTools {
                biome: Some(fake_tool(
                    tmp.path(),
                    NodeJsToolKind::Biome,
                    "#!/bin/sh\ncat >/dev/null\nexit 1\n",
                )),
                prettier: Some(fake_tool(
                    tmp.path(),
                    NodeJsToolKind::Prettier,
                    "#!/bin/sh\ncat >/dev/null\nprintf 'prettier-fallback\\n'\n",
                )),
                eslint: None,
            };
            let res = format_js_document_with_tools(
                &tools_fallback,
                &tmp.path().join("src/styles.scss"),
                ".a{color:red}",
                Duration::from_secs(2),
            )
            .await
            .expect("prettier fallback");
            assert_eq!(res.tool, NodeJsToolKind::Prettier);
            assert_eq!(res.formatted_text, "prettier-fallback\n");
        }

        #[tokio::test]
        async fn format_returns_none_on_syntax_error_or_timeout() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let file = tmp.path().join("src/broken.ts");

            // Syntax error (non-zero exit) -> None (never destroys original file)
            let err_tools = JsProjectTools {
                biome: None,
                prettier: Some(fake_tool(
                    tmp.path(),
                    NodeJsToolKind::Prettier,
                    "#!/bin/sh\ncat >/dev/null\nexit 2\n",
                )),
                eslint: None,
            };
            assert!(
                format_js_document_with_tools(
                    &err_tools,
                    &file,
                    "const = ;",
                    Duration::from_secs(2)
                )
                .await
                .is_none()
            );

            // Timeout -> None
            let slow_tools = JsProjectTools {
                biome: None,
                prettier: Some(fake_tool(
                    tmp.path(),
                    NodeJsToolKind::Prettier,
                    "#!/bin/sh\nsleep 2\nprintf 'late\\n'\n",
                )),
                eslint: None,
            };
            assert!(
                format_js_document_with_tools(
                    &slow_tools,
                    &file,
                    "const x = 1;",
                    Duration::from_millis(80),
                )
                .await
                .is_none()
            );
        }

        #[tokio::test]
        async fn fix_runs_biome_write_or_eslint_fix_dry_run() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let file = tmp.path().join("src/index.ts");

            let biome_tools = JsProjectTools {
                biome: Some(fake_tool(
                    tmp.path(),
                    NodeJsToolKind::Biome,
                    "#!/bin/sh\ncat >/dev/null\nprintf 'const fixed = 1;\\n'\nexit 0\n",
                )),
                prettier: None,
                eslint: None,
            };
            let biome_res = fix_js_document_with_tools(
                &biome_tools,
                &file,
                "var fixed = 1\n",
                Duration::from_secs(2),
            )
            .await
            .expect("biome fix");
            assert_eq!(biome_res.tool, NodeJsToolKind::Biome);
            assert_eq!(biome_res.fixed_text, "const fixed = 1;\n");

            let eslint_tools = JsProjectTools {
                biome: None,
                prettier: None,
                eslint: Some(fake_tool(
                    tmp.path(),
                    NodeJsToolKind::Eslint,
                    "#!/bin/sh\ncat >/dev/null\nprintf '%s' '[{\"messages\":[],\"output\":\"const fixed = 2;\\n\"}]'\nexit 0\n",
                )),
            };
            let eslint_res = fix_js_document_with_tools(
                &eslint_tools,
                &file,
                "var fixed = 2\n",
                Duration::from_secs(2),
            )
            .await
            .expect("eslint fix");
            assert_eq!(eslint_res.tool, NodeJsToolKind::Eslint);
            assert_eq!(eslint_res.fixed_text, "const fixed = 2;\n");
        }
    }
}
