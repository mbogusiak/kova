//! Vitest, Jest, and Playwright command builder and streaming output parser (`KOVA-127`).
//!
//! Detects the JS/TS test framework from `package.json`, builds package-manager-aware
//! `<pm> exec ...` commands using [`NodePackageManager`], and parses Vitest / Jest / Playwright
//! CLI output into [`TestEvent`]s for the Test Runner panel.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use kova_core::NodePackageManager;
use kova_tools::junit::{BuildTool, OutputStream, TestCommand, TestEvent, TestId, TestOutcome};

/// Supported JavaScript / TypeScript test frameworks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JsTestFramework {
    /// Vitest (`vitest run`).
    Vitest,
    /// Jest (`jest`).
    Jest,
    /// Playwright Test (`playwright test`).
    Playwright,
}

impl JsTestFramework {
    /// Human-readable framework name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Vitest => "Vitest",
            Self::Jest => "Jest",
            Self::Playwright => "Playwright",
        }
    }
}

/// Resolves the nearest directory containing `package.json` between `file` and `project_root`
/// (inclusive), falling back to `project_root`.
#[must_use]
pub fn resolve_node_package_root(project_root: &Path, file: Option<&Path>) -> PathBuf {
    if let Some(target_file) = file
        && target_file.starts_with(project_root)
    {
        let mut cur = target_file.parent();
        while let Some(dir) = cur {
            if dir.join("package.json").is_file() {
                return dir.to_path_buf();
            }
            if dir == project_root {
                break;
            }
            cur = dir.parent();
        }
    }
    project_root.to_path_buf()
}

/// Detects the JS/TS test framework for `project_root` by inspecting `package.json`
/// (`devDependencies`, `dependencies`, `scripts`) and config files.
///
/// When `file` points to an end-to-end / Playwright spec (e.g. under `e2e/` or `*.e2e.*`)
/// and `@playwright/test` is installed, [`JsTestFramework::Playwright`] takes precedence.
#[must_use]
pub fn detect_js_test_framework(
    project_root: &Path,
    file: Option<&Path>,
) -> Option<JsTestFramework> {
    let manifest_text = std::fs::read_to_string(project_root.join("package.json")).ok();
    let manifest: Option<serde_json::Value> = manifest_text
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());

    let has_dep = |name: &str| -> bool {
        manifest.as_ref().is_some_and(|json| {
            ["devDependencies", "dependencies"]
                .iter()
                .any(|section| json.get(*section).and_then(|m| m.get(name)).is_some())
        })
    };

    let has_vitest = has_dep("vitest") || has_config_file(project_root, "vitest.config");
    let has_jest = has_dep("jest")
        || has_dep("@jest/core")
        || has_dep("ts-jest")
        || has_dep("react-scripts")
        || has_config_file(project_root, "jest.config");
    let has_playwright = has_dep("@playwright/test")
        || has_dep("playwright")
        || has_config_file(project_root, "playwright.config");

    if has_playwright && file.is_some_and(looks_like_playwright_file) {
        return Some(JsTestFramework::Playwright);
    }

    if has_vitest {
        return Some(JsTestFramework::Vitest);
    }
    if has_jest {
        return Some(JsTestFramework::Jest);
    }
    if has_playwright {
        return Some(JsTestFramework::Playwright);
    }

    if let Some(script) = manifest
        .as_ref()
        .and_then(|json| json.get("scripts"))
        .and_then(|scripts| scripts.get("test"))
        .and_then(serde_json::Value::as_str)
    {
        let lower = script.to_ascii_lowercase();
        if lower.contains("vitest") {
            return Some(JsTestFramework::Vitest);
        }
        if lower.contains("jest") {
            return Some(JsTestFramework::Jest);
        }
        if lower.contains("playwright") {
            return Some(JsTestFramework::Playwright);
        }
    }

    None
}

fn has_config_file(root: &Path, stem: &str) -> bool {
    ["ts", "mts", "cts", "js", "mjs", "cjs"]
        .iter()
        .any(|ext| root.join(format!("{stem}.{ext}")).is_file())
}

fn looks_like_playwright_file(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.contains("/e2e/")
        || lower.contains("\\e2e\\")
        || lower.contains("/playwright/")
        || lower.contains("\\playwright\\")
        || lower.contains(".e2e.")
}

/// Builds a [`TestCommand`] for running Vitest, Jest, or Playwright via `package_manager`.
///
/// Command formats:
/// - **Vitest**: `<pm> exec [--] vitest run [<file>] [-t <pattern>]`
/// - **Jest**: `<pm> exec [--] jest [<file>] [-t <pattern>]`
/// - **Playwright**: `<pm> exec [--] playwright test [<file>] [-g <pattern>]`
///
/// `npm` receives `--` after `exec` so npm does not consume `-t` / `-g` flags.
#[must_use]
pub fn build_js_test_command(
    framework: JsTestFramework,
    package_manager: NodePackageManager,
    project_root: &Path,
    file: Option<&Path>,
    targets: &[String],
    env: &BTreeMap<String, String>,
) -> TestCommand {
    let mut args = vec!["exec".to_owned()];
    if package_manager == NodePackageManager::Npm {
        args.push("--".to_owned());
    }

    match framework {
        JsTestFramework::Vitest => {
            args.push("vitest".to_owned());
            args.push("run".to_owned());
        }
        JsTestFramework::Jest => {
            args.push("jest".to_owned());
        }
        JsTestFramework::Playwright => {
            args.push("playwright".to_owned());
            args.push("test".to_owned());
        }
    }

    if let Some(target_file) = file {
        let rel = target_file
            .strip_prefix(project_root)
            .unwrap_or(target_file);
        let rel_str = rel.to_string_lossy();
        if !rel_str.is_empty() {
            args.push(rel_str.into_owned());
        }
    }

    let non_empty_targets: Vec<String> = targets
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(escape_js_regex_pattern)
        .collect();

    if !non_empty_targets.is_empty() {
        let filter_flag = match framework {
            JsTestFramework::Vitest | JsTestFramework::Jest => "-t",
            JsTestFramework::Playwright => "-g",
        };
        args.push(filter_flag.to_owned());
        args.push(non_empty_targets.join("|"));
    }

    TestCommand {
        tool: BuildTool::Node,
        program: PathBuf::from(package_manager.command_name()),
        args,
        working_dir: project_root.to_path_buf(),
        env: env.clone(),
        report_dirs: Vec::new(),
    }
}

/// Plans a JS/TS test command for `project_root` (resolving monorepo package root,
/// framework, and [`NodePackageManager`]), returning `None` if no supported JS test framework
/// is detected.
#[must_use]
pub fn plan_js_test_command(
    project_root: &Path,
    file: Option<&Path>,
    targets: &[String],
    env: &BTreeMap<String, String>,
) -> Option<TestCommand> {
    let package_root = resolve_node_package_root(project_root, file);
    let framework = detect_js_test_framework(&package_root, file)
        .or_else(|| detect_js_test_framework(project_root, file))?;
    let pm = if has_node_lockfile(&package_root) {
        NodePackageManager::detect(&package_root)
    } else {
        NodePackageManager::detect(project_root)
            .or_else(|| NodePackageManager::detect(&package_root))
    }
    .unwrap_or(NodePackageManager::Npm);
    Some(build_js_test_command(
        framework,
        pm,
        &package_root,
        file,
        targets,
        env,
    ))
}

fn has_node_lockfile(dir: &Path) -> bool {
    [
        "pnpm-lock.yaml",
        "yarn.lock",
        "bun.lock",
        "bun.lockb",
        "package-lock.json",
    ]
    .iter()
    .any(|name| dir.join(name).is_file())
}

fn escape_js_regex_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------------------
// Streaming output parser for Vitest / Jest / Playwright
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PendingJsFailure {
    id: TestId,
    duration_ms: u64,
    lines: Vec<String>,
}

/// Stateful streaming parser converting Vitest, Jest, and Playwright CLI output lines into
/// [`TestEvent`]s for the Test Runner panel.
#[derive(Debug, Default)]
pub struct JsTestOutputParser {
    current_file: Option<String>,
    jest_suite_stack: Vec<(usize, String)>,
    pending_failures: HashMap<String, PendingJsFailure>,
    failure_order: Vec<String>,
    active_failure_key: Option<String>,
    in_failure_summary: bool,
}

impl JsTestOutputParser {
    /// Creates an empty parser.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one stdout or stderr line and returns zero or more [`TestEvent`]s.
    pub fn parse_line(&mut self, raw_line: &str) -> Vec<TestEvent> {
        let stripped = strip_ansi(raw_line);
        let line = stripped.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim();
        let mut events = Vec::new();

        if trimmed.is_empty() {
            if let Some(key) = &self.active_failure_key
                && let Some(failure) = self.pending_failures.get_mut(key)
                && !failure.lines.is_empty()
            {
                failure.lines.push(String::new());
            }
            return events;
        }

        // Vitest failure section divider: `⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯`
        if trimmed.starts_with('⎯') || trimmed.starts_with("───") {
            if trimmed.contains("Failed Tests") {
                self.in_failure_summary = true;
            }
            self.active_failure_key = None;
            return events;
        }

        // End of output summaries across Vitest / Jest / Playwright.
        if is_summary_terminator(trimmed) {
            self.active_failure_key = None;
            self.in_failure_summary = false;
            return events;
        }

        if self.try_parse_failure_header(trimmed, &mut events) {
            return events;
        }

        // File header lines: `PASS src/Button.test.tsx`, `FAIL src/Button.test.tsx`
        if let Some(file) = parse_jest_file_header(trimmed) {
            self.current_file = Some(file);
            self.jest_suite_stack.clear();
            self.active_failure_key = None;
            return events;
        }

        // If inside a failure detail block, capture lines into the active failure.
        if let Some(key) = &self.active_failure_key {
            if let Some(failure) = self.pending_failures.get_mut(key) {
                failure.lines.push(line.to_owned());
                events.push(TestEvent::Output {
                    id: Some(failure.id.clone()),
                    stream: OutputStream::Stderr,
                    text: line.to_owned(),
                });
            }
            return events;
        }

        if self.try_parse_result_line(trimmed, &mut events) {
            return events;
        }

        // Indented Jest `describe` block header inside a file (e.g. `  Button`).
        if !self.in_failure_summary
            && self.current_file.is_some()
            && let Some((indent, suite_name)) = parse_jest_suite_header(line)
        {
            while self
                .jest_suite_stack
                .last()
                .is_some_and(|(prev_indent, _)| *prev_indent >= indent)
            {
                self.jest_suite_stack.pop();
            }
            self.jest_suite_stack.push((indent, suite_name));
        }

        events
    }

    fn try_parse_failure_header(&mut self, trimmed: &str, events: &mut Vec<TestEvent>) -> bool {
        // Vitest failure detail header: `FAIL  src/Button.test.tsx > Button > handles click`
        if let Some((class_name, method)) = parse_vitest_failure_header(trimmed) {
            let key = self.ensure_pending_failure(&class_name, &method, 0, events);
            self.active_failure_key = Some(key);
            self.in_failure_summary = true;
            return true;
        }

        // Jest failure detail header: `● Button › handles click`
        if let Some(rest) = trimmed.strip_prefix("● ") {
            let (class_name, method) =
                split_hierarchy_name(rest.trim(), self.current_file.as_deref());
            let key = self.ensure_pending_failure(&class_name, &method, 0, events);
            self.active_failure_key = Some(key);
            self.in_failure_summary = true;
            return true;
        }

        // Playwright failure detail header: `1) [chromium] › e2e/login.spec.ts:12:3 › Login › rejects`
        if let Some((file_suite, class_name, method)) = parse_playwright_failure_header(trimmed) {
            self.current_file = Some(file_suite);
            let key = self.ensure_pending_failure(&class_name, &method, 0, events);
            self.active_failure_key = Some(key);
            self.in_failure_summary = true;
            return true;
        }

        false
    }

    fn try_parse_result_line(&mut self, trimmed: &str, events: &mut Vec<TestEvent>) -> bool {
        // Playwright list-reporter line:
        // `✓  1 [chromium] › e2e/login.spec.ts:5:3 › Login › signs in (1.2s)`
        if let Some(pw) = parse_playwright_test_line(trimmed) {
            self.current_file = Some(pw.file.clone());
            self.record_test_result(
                &pw.class_name,
                &pw.method,
                Some(&pw.file),
                pw.status,
                pw.duration_ms,
                events,
            );
            return true;
        }

        // Vitest file summary line: `✓ src/Button.test.tsx (2)` or `× src/Button.test.tsx (2 tests | 1 failed) 18ms`
        if let Some(file) = parse_vitest_file_summary(trimmed) {
            self.current_file = Some(file);
            self.jest_suite_stack.clear();
            return true;
        }

        // Vitest / Jest individual test result line:
        // `✓ Button > renders label 5ms`, `✕ handles click (12 ms)`, `↓ skipped case`
        if let Some(item) = parse_vitest_or_jest_test_line(trimmed) {
            let (class_name, method) = if item.name.contains(" > ") || item.name.contains(" › ") {
                split_hierarchy_name(&item.name, self.current_file.as_deref())
            } else if !self.jest_suite_stack.is_empty() {
                let suite = self
                    .jest_suite_stack
                    .iter()
                    .map(|(_, s)| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" > ");
                (suite, item.name)
            } else {
                let fallback = self
                    .current_file
                    .clone()
                    .unwrap_or_else(|| "tests".to_owned());
                (fallback, item.name)
            };

            let file_suite = self.current_file.clone();
            self.record_test_result(
                &class_name,
                &method,
                file_suite.as_deref(),
                item.status,
                item.duration_ms,
                events,
            );
            return true;
        }

        false
    }

    /// Flushes all pending failed tests with their collected error messages and stacktraces.
    pub fn finish(&mut self) -> Vec<TestEvent> {
        self.active_failure_key = None;
        let mut out = Vec::new();
        for key in self.failure_order.drain(..) {
            if let Some(failure) = self.pending_failures.remove(&key) {
                let stacktrace = trim_blank_edges(&failure.lines).join("\n");
                let message = extract_first_error_message(&failure.lines).unwrap_or_else(|| {
                    format!(
                        "Test `{}` failed",
                        failure
                            .id
                            .method
                            .as_deref()
                            .unwrap_or(&failure.id.class_name)
                    )
                });
                out.push(TestEvent::TestFinished {
                    id: failure.id,
                    outcome: TestOutcome::failed(failure.duration_ms, message, stacktrace),
                });
            }
        }
        self.pending_failures.clear();
        out
    }

    fn record_test_result(
        &mut self,
        class_name: &str,
        method: &str,
        suite: Option<&str>,
        status: ParsedStatus,
        duration_ms: u64,
        events: &mut Vec<TestEvent>,
    ) {
        let mut id = TestId::method(class_name.to_owned(), method.to_owned());
        if let Some(suite_name) = suite {
            id = id.in_suite(suite_name.to_owned());
        }
        match status {
            ParsedStatus::Passed => {
                events.push(TestEvent::TestStarted(id.clone()));
                events.push(TestEvent::TestFinished {
                    id,
                    outcome: TestOutcome::passed(duration_ms),
                });
            }
            ParsedStatus::Skipped => {
                events.push(TestEvent::TestStarted(id.clone()));
                events.push(TestEvent::TestFinished {
                    id,
                    outcome: TestOutcome::ignored(),
                });
            }
            ParsedStatus::Failed => {
                let key = failure_key(class_name, method);
                if !self.pending_failures.contains_key(&key) {
                    events.push(TestEvent::TestStarted(id.clone()));
                    self.failure_order.push(key.clone());
                    self.pending_failures.insert(
                        key,
                        PendingJsFailure {
                            id,
                            duration_ms,
                            lines: Vec::new(),
                        },
                    );
                }
            }
        }
    }

    fn ensure_pending_failure(
        &mut self,
        class_name: &str,
        method: &str,
        duration_ms: u64,
        events: &mut Vec<TestEvent>,
    ) -> String {
        let exact = failure_key(class_name, method);
        if self.pending_failures.contains_key(&exact) {
            return exact;
        }
        // Match an already-recorded failure whose method matches and class_name ends with or matches.
        if let Some(existing) = self
            .failure_order
            .iter()
            .find(|key| {
                self.pending_failures.get(*key).is_some_and(|pending| {
                    pending.id.method.as_deref() == Some(method)
                        && (pending.id.class_name == class_name
                            || pending.id.class_name.ends_with(class_name)
                            || class_name.ends_with(&pending.id.class_name))
                })
            })
            .cloned()
        {
            return existing;
        }

        let mut id = TestId::method(class_name.to_owned(), method.to_owned());
        if let Some(suite_name) = &self.current_file {
            id = id.in_suite(suite_name.clone());
        }
        events.push(TestEvent::TestStarted(id.clone()));
        self.failure_order.push(exact.clone());
        self.pending_failures.insert(
            exact.clone(),
            PendingJsFailure {
                id,
                duration_ms,
                lines: Vec::new(),
            },
        );
        exact
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedStatus {
    Passed,
    Failed,
    Skipped,
}

#[derive(Debug)]
struct ParsedTestLine {
    status: ParsedStatus,
    name: String,
    duration_ms: u64,
}

#[derive(Debug)]
struct ParsedPlaywrightLine {
    status: ParsedStatus,
    file: String,
    class_name: String,
    method: String,
    duration_ms: u64,
}

fn failure_key(class_name: &str, method: &str) -> String {
    format!("{class_name}::{method}")
}

fn is_summary_terminator(trimmed: &str) -> bool {
    trimmed.starts_with("Test Files")
        || trimmed.starts_with("Test Suites:")
        || trimmed.starts_with("Tests:")
        || trimmed.starts_with("Snapshots:")
        || trimmed.starts_with("Start at")
        || trimmed.starts_with("Duration")
        || trimmed.starts_with("Time:")
        || trimmed.starts_with("Ran all test suites")
}

fn parse_jest_file_header(trimmed: &str) -> Option<String> {
    let rest = trimmed
        .strip_prefix("PASS ")
        .or_else(|| trimmed.strip_prefix("FAIL "))?
        .trim();
    // Vitest failure detail header has ` > ` separator (e.g. `FAIL  src/a.test.ts > suite > test`).
    if rest.contains(" > ") {
        return None;
    }
    let file = rest.split_once(" (").map_or(rest, |(head, _)| head).trim();
    looks_like_test_file_token(file).then(|| file.to_owned())
}

fn parse_vitest_failure_header(trimmed: &str) -> Option<(String, String)> {
    let rest = trimmed.strip_prefix("FAIL ")?.trim();
    if !rest.contains(" > ") {
        return None;
    }
    let parts: Vec<&str> = rest
        .split(" > ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() < 2 {
        return None;
    }
    let method = (*parts.last()?).to_owned();
    let class_parts = if parts.len() > 2 && looks_like_test_file_token(parts[0]) {
        &parts[1..parts.len() - 1]
    } else {
        &parts[..parts.len() - 1]
    };
    Some((class_parts.join(" > "), method))
}

fn parse_vitest_file_summary(trimmed: &str) -> Option<String> {
    let rest = strip_status_prefix(trimmed)?.1.trim();
    let first_token = rest.split_whitespace().next()?;
    if !looks_like_test_file_token(first_token) {
        return None;
    }
    let after = rest[first_token.len()..].trim();
    if after.starts_with('(') || after.is_empty() {
        Some(first_token.to_owned())
    } else {
        None
    }
}

fn parse_vitest_or_jest_test_line(trimmed: &str) -> Option<ParsedTestLine> {
    let (status, rest) = strip_status_prefix(trimmed)?;
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    // Strip Jest `skipped ` / `todo ` keyword after `○`.
    let rest = if status == ParsedStatus::Skipped {
        rest.strip_prefix("skipped ")
            .or_else(|| rest.strip_prefix("todo "))
            .unwrap_or(rest)
            .trim()
    } else {
        rest
    };

    let (name_raw, duration_ms) = split_trailing_duration(rest);
    let name = name_raw.trim();
    if name.is_empty() {
        return None;
    }
    Some(ParsedTestLine {
        status,
        name: name.to_owned(),
        duration_ms,
    })
}

fn strip_status_prefix(trimmed: &str) -> Option<(ParsedStatus, &str)> {
    if let Some(rest) = trimmed
        .strip_prefix('✓')
        .or_else(|| trimmed.strip_prefix('√'))
        .or_else(|| trimmed.strip_prefix('✔'))
    {
        return Some((ParsedStatus::Passed, rest));
    }
    if let Some(rest) = trimmed
        .strip_prefix('×')
        .or_else(|| trimmed.strip_prefix('✕'))
        .or_else(|| trimmed.strip_prefix('✖'))
        .or_else(|| trimmed.strip_prefix('✘'))
    {
        return Some((ParsedStatus::Failed, rest));
    }
    if let Some(rest) = trimmed
        .strip_prefix('↓')
        .or_else(|| trimmed.strip_prefix('○'))
        .or_else(|| trimmed.strip_prefix("- "))
    {
        return Some((ParsedStatus::Skipped, rest));
    }
    None
}

fn parse_playwright_test_line(trimmed: &str) -> Option<ParsedPlaywrightLine> {
    let (status, rest) = strip_status_prefix(trimmed)?;
    if !rest.contains(" › ") {
        return None;
    }
    let (body, duration_ms) = split_trailing_duration(rest.trim());
    let segments: Vec<&str> = body
        .split(" › ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segments.len() < 3 {
        return None;
    }
    // Segment 0: `1 [chromium]` (or `[chromium]`), Segment 1: `e2e/login.spec.ts:5:3`
    let file_seg = segments[1];
    let file = file_seg
        .split_once(':')
        .map_or(file_seg, |(path, _)| path)
        .trim();
    if !looks_like_test_file_token(file) {
        return None;
    }
    let method = (*segments.last()?).to_owned();
    let class_name = if segments.len() > 3 {
        segments[2..segments.len() - 1].join(" > ")
    } else {
        file.to_owned()
    };
    Some(ParsedPlaywrightLine {
        status,
        file: file.to_owned(),
        class_name,
        method,
        duration_ms,
    })
}

fn parse_playwright_failure_header(trimmed: &str) -> Option<(String, String, String)> {
    // e.g. `1) [chromium] › e2e/login.spec.ts:12:3 › Login › rejects bad password ───`
    let (num_part, rest) = trimmed.split_once(") ")?;
    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let cleaned = rest.trim_end_matches(['─', '-', ' ']);
    if !cleaned.contains(" › ") {
        return None;
    }
    let segments: Vec<&str> = cleaned
        .split(" › ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segments.len() < 3 {
        return None;
    }
    let file_seg = segments[1];
    let file = file_seg
        .split_once(':')
        .map_or(file_seg, |(path, _)| path)
        .trim();
    if !looks_like_test_file_token(file) {
        return None;
    }
    let method = (*segments.last()?).to_owned();
    let class_name = if segments.len() > 3 {
        segments[2..segments.len() - 1].join(" > ")
    } else {
        file.to_owned()
    };
    Some((file.to_owned(), class_name, method))
}

fn parse_jest_suite_header(line: &str) -> Option<(usize, String)> {
    let indent = line.bytes().take_while(|b| *b == b' ').count();
    if indent < 2 {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("at ")
        || trimmed.starts_with("console.")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("expect(")
        || trimmed.starts_with("Expected:")
        || trimmed.starts_with("Received:")
        || trimmed.contains('|')
    {
        return None;
    }
    Some((indent, trimmed.to_owned()))
}

fn split_hierarchy_name(raw: &str, fallback_file: Option<&str>) -> (String, String) {
    let sep = if raw.contains(" > ") {
        " > "
    } else if raw.contains(" › ") {
        " › "
    } else {
        let suite = fallback_file.unwrap_or("tests").to_owned();
        return (suite, raw.trim().to_owned());
    };
    let parts: Vec<&str> = raw
        .split(sep)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() >= 2 {
        let method = parts[parts.len() - 1].to_owned();
        let class_parts = if parts.len() > 2 && looks_like_test_file_token(parts[0]) {
            &parts[1..parts.len() - 1]
        } else {
            &parts[..parts.len() - 1]
        };
        (class_parts.join(" > "), method)
    } else {
        let suite = fallback_file.unwrap_or("tests").to_owned();
        (suite, raw.trim().to_owned())
    }
}

fn split_trailing_duration(input: &str) -> (&str, u64) {
    let trimmed = input.trim_end();
    // Parenthesized duration: `renders label (12 ms)` or `signs in (1.2s)`
    if let Some(open) = trimmed.rfind('(')
        && trimmed.ends_with(')')
    {
        let inside = &trimmed[open + 1..trimmed.len() - 1];
        if let Some(ms) = parse_duration_ms(inside) {
            return (trimmed[..open].trim_end(), ms);
        }
    }
    // Bare trailing duration: `renders label 12ms` or `renders label 1.5s`
    if let Some((head, tail)) = trimmed.rsplit_once(' ')
        && let Some(ms) = parse_duration_ms(tail)
    {
        return (head.trim_end(), ms);
    }
    (trimmed, 0)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "non-negative test duration in seconds converted to milliseconds"
)]
fn parse_duration_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if let Some(ms_str) = s.strip_suffix("ms") {
        let val = ms_str.trim().parse::<f64>().ok()?;
        if val >= 0.0 && val.is_finite() {
            return Some(val.round() as u64);
        }
    } else if let Some(sec_str) = s.strip_suffix('s') {
        let val = sec_str.trim().parse::<f64>().ok()?;
        if val >= 0.0 && val.is_finite() {
            return Some((val * 1000.0).round() as u64);
        }
    }
    None
}

fn looks_like_test_file_token(token: &str) -> bool {
    [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"]
        .iter()
        .any(|ext| token.ends_with(ext))
}

fn extract_first_error_message(lines: &[String]) -> Option<String> {
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("AssertionError")
            || trimmed.starts_with("Error:")
            || trimmed.starts_with("TypeError:")
            || trimmed.starts_with("ReferenceError:")
            || trimmed.starts_with("expect(")
        {
            return Some(trimmed.to_owned());
        }
    }
    lines
        .iter()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .map(str::to_owned)
}

fn trim_blank_edges(lines: &[String]) -> &[String] {
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(start, |idx| idx + 1);
    &lines[start..end]
}

/// Strips ANSI CSI escape sequences (colors, cursor codes) from `input`.
#[must_use]
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert JS test command building and output parsing"
)]
mod tests {
    use kova_tools::junit::{TestRun, TestStatus, parse_stacktrace};

    use super::*;

    #[test]
    fn builds_vitest_commands_for_all_package_managers() {
        let root = PathBuf::from("/workspace/app");
        let file = root.join("src/Button.test.tsx");
        let env = BTreeMap::new();

        let pnpm = build_js_test_command(
            JsTestFramework::Vitest,
            NodePackageManager::Pnpm,
            &root,
            Some(&file),
            &["Button renders label".to_owned()],
            &env,
        );
        assert_eq!(pnpm.program, PathBuf::from("pnpm"));
        assert_eq!(
            pnpm.args,
            vec![
                "exec",
                "vitest",
                "run",
                "src/Button.test.tsx",
                "-t",
                "Button renders label"
            ]
        );

        let npm = build_js_test_command(
            JsTestFramework::Vitest,
            NodePackageManager::Npm,
            &root,
            Some(&file),
            &["renders (primary)".to_owned()],
            &env,
        );
        assert_eq!(npm.program, PathBuf::from("npm"));
        assert_eq!(
            npm.args,
            vec![
                "exec",
                "--",
                "vitest",
                "run",
                "src/Button.test.tsx",
                "-t",
                r"renders \(primary\)"
            ]
        );

        let yarn = build_js_test_command(
            JsTestFramework::Vitest,
            NodePackageManager::Yarn,
            &root,
            Some(&file),
            &[],
            &env,
        );
        assert_eq!(yarn.program, PathBuf::from("yarn"));
        assert_eq!(
            yarn.args,
            vec!["exec", "vitest", "run", "src/Button.test.tsx"]
        );

        let bun = build_js_test_command(
            JsTestFramework::Vitest,
            NodePackageManager::Bun,
            &root,
            Some(&file),
            &["Button".to_owned()],
            &env,
        );
        assert_eq!(bun.program, PathBuf::from("bun"));
        assert_eq!(
            bun.args,
            vec![
                "exec",
                "vitest",
                "run",
                "src/Button.test.tsx",
                "-t",
                "Button"
            ]
        );
    }

    #[test]
    fn builds_jest_and_playwright_commands() {
        let root = PathBuf::from("/workspace/app");
        let env = BTreeMap::new();

        let jest = build_js_test_command(
            JsTestFramework::Jest,
            NodePackageManager::Pnpm,
            &root,
            Some(&root.join("src/App.test.ts")),
            &["App mounts".to_owned()],
            &env,
        );
        assert_eq!(jest.program, PathBuf::from("pnpm"));
        assert_eq!(
            jest.args,
            vec!["exec", "jest", "src/App.test.ts", "-t", "App mounts"]
        );

        let playwright = build_js_test_command(
            JsTestFramework::Playwright,
            NodePackageManager::Yarn,
            &root,
            Some(&root.join("e2e/login.spec.ts")),
            &["Login signs in".to_owned()],
            &env,
        );
        assert_eq!(playwright.program, PathBuf::from("yarn"));
        assert_eq!(
            playwright.args,
            vec![
                "exec",
                "playwright",
                "test",
                "e2e/login.spec.ts",
                "-g",
                "Login signs in"
            ]
        );
    }

    #[test]
    fn detects_framework_from_package_json_and_monorepo_root() {
        let tmp = tempfile::tempdir().unwrap();
        let web = tmp.path().join("apps/web");
        std::fs::create_dir_all(web.join("src")).unwrap();
        std::fs::write(
            web.join("package.json"),
            r#"{"devDependencies":{"vitest":"^2.0.0","@playwright/test":"^1.45.0"}}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join("pnpm-lock.yaml"), "").unwrap();

        let unit_file = web.join("src/Button.test.tsx");
        let e2e_file = web.join("e2e/login.spec.ts");
        assert_eq!(
            detect_js_test_framework(&web, Some(&unit_file)),
            Some(JsTestFramework::Vitest)
        );
        assert_eq!(
            detect_js_test_framework(&web, Some(&e2e_file)),
            Some(JsTestFramework::Playwright)
        );

        let cmd = plan_js_test_command(
            tmp.path(),
            Some(&unit_file),
            &["renders".to_owned()],
            &BTreeMap::new(),
        )
        .expect("vitest command");
        assert_eq!(cmd.working_dir, web);
        assert_eq!(cmd.program, PathBuf::from("pnpm"));
        assert_eq!(
            cmd.args,
            vec![
                "exec",
                "vitest",
                "run",
                "src/Button.test.tsx",
                "-t",
                "renders"
            ]
        );
    }

    #[test]
    fn parses_vitest_output_with_pass_fail_skip_and_clickable_frame() {
        let lines = [
            " \x1b[32m✓\x1b[39m src/Button.test.tsx (3 tests | 1 failed | 1 skipped) 24ms",
            "   ✓ Button > renders label 5ms",
            "   × Button > handles click 11ms",
            "   ↓ Button > skipped case",
            "",
            "⎯⎯⎯⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯⎯⎯⎯",
            "",
            " FAIL  src/Button.test.tsx > Button > handles click",
            "AssertionError: expected 'Submit' to be 'Save'",
            " ❯ src/Button.test.tsx:24:20",
            "    23|   expect(btn.textContent).toBe('Save')",
            "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯",
            " Test Files  1 failed (1)",
        ];

        let mut parser = JsTestOutputParser::new();
        let mut events = Vec::new();
        for line in lines {
            events.extend(parser.parse_line(line));
        }
        events.extend(parser.finish());

        let mut run = TestRun::new("vitest", Vec::new());
        run.apply_batch(events);

        let counts = run.counts();
        assert_eq!(counts.passed, 1);
        assert_eq!(counts.failed, 1);
        assert_eq!(counts.ignored, 1);
        assert_eq!(counts.total, 3);

        let failed_id = run.first_failed().expect("failed test");
        let failed = run.node(failed_id).expect("failed node");
        assert_eq!(failed.name, "handles click");
        assert_eq!(failed.status, TestStatus::Failed);
        assert_eq!(failed.duration_ms, 11);
        assert!(
            failed
                .message
                .as_deref()
                .is_some_and(|m| m.contains("expected 'Submit' to be 'Save'"))
        );
        let trace = failed.stacktrace.as_deref().expect("stacktrace");
        let frames = parse_stacktrace(trace);
        assert!(frames.iter().any(|line| {
            matches!(
                line,
                kova_tools::junit::TraceLine::Frame(f)
                    if f.file.as_deref() == Some("src/Button.test.tsx") && f.line == Some(24)
            )
        }));
    }

    #[test]
    fn parses_jest_output_with_nested_describe_and_failure_frame() {
        let lines = [
            " FAIL  src/Button.test.tsx",
            "  Button",
            "    ✓ renders label (4 ms)",
            "    ✕ handles click (9 ms)",
            "    ○ skipped handles edge case",
            "",
            "  ● Button › handles click",
            "",
            "    expect(received).toBe(expected) // Object.is equality",
            "",
            "    Expected: \"Save\"",
            "    Received: \"Submit\"",
            "",
            "      at Object.<anonymous> (src/Button.test.tsx:23:50)",
            "",
            "Test Suites: 1 failed, 1 total",
        ];

        let mut parser = JsTestOutputParser::new();
        let mut events = Vec::new();
        for line in lines {
            events.extend(parser.parse_line(line));
        }
        events.extend(parser.finish());

        let mut run = TestRun::new("jest", Vec::new());
        run.apply_batch(events);

        let counts = run.counts();
        assert_eq!(counts.passed, 1);
        assert_eq!(counts.failed, 1);
        assert_eq!(counts.ignored, 1);
        assert_eq!(counts.total, 3);

        let failed_id = run.first_failed().expect("failed test");
        let failed = run.node(failed_id).expect("failed node");
        assert_eq!(failed.name, "handles click");
        assert_eq!(failed.duration_ms, 9);
        let trace = failed.stacktrace.as_deref().expect("stacktrace");
        let frames = parse_stacktrace(trace);
        assert!(frames.iter().any(|line| {
            matches!(
                line,
                kova_tools::junit::TraceLine::Frame(f)
                    if f.file.as_deref() == Some("src/Button.test.tsx") && f.line == Some(23)
            )
        }));
    }

    #[test]
    fn parses_playwright_output_with_pass_fail_and_skip() {
        let lines = [
            "  ✓  1 [chromium] › e2e/login.spec.ts:5:3 › Login › signs in (1.2s)",
            "  ✘  2 [chromium] › e2e/login.spec.ts:12:3 › Login › rejects bad password (450ms)",
            "  -  3 [chromium] › e2e/login.spec.ts:20:3 › Login › skipped flow",
            "",
            "  1) [chromium] › e2e/login.spec.ts:12:3 › Login › rejects bad password ───────",
            "",
            "    Error: expect(locator).toBeVisible() failed",
            "",
            "      at e2e/login.spec.ts:15:30",
        ];

        let mut parser = JsTestOutputParser::new();
        let mut events = Vec::new();
        for line in lines {
            events.extend(parser.parse_line(line));
        }
        events.extend(parser.finish());

        let mut run = TestRun::new("playwright", Vec::new());
        run.apply_batch(events);

        let counts = run.counts();
        assert_eq!(counts.passed, 1);
        assert_eq!(counts.failed, 1);
        assert_eq!(counts.ignored, 1);
        assert_eq!(counts.total, 3);

        let failed_id = run.first_failed().expect("failed test");
        let failed = run.node(failed_id).expect("failed node");
        assert_eq!(failed.name, "rejects bad password");
        assert_eq!(failed.duration_ms, 450);
        assert!(
            failed
                .message
                .as_deref()
                .is_some_and(|m| m.contains("expect(locator).toBeVisible()"))
        );
    }
}
