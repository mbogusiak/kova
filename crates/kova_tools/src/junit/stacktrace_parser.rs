//! JVM stack trace parser turning `at com.acme.Foo.bar(Foo.java:42)` frames into clickable
//! source links (`KOVA-040`).

use std::path::{Path, PathBuf};

/// One parsed `at …` frame of a JVM stack trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackFrame {
    /// Fully qualified declaring class, e.g. `com.acme.Foo$Inner` (module / class-loader prefixes
    /// such as `java.base/` or `app//` are stripped).
    pub class_name: String,
    /// Method name (`<init>`, `lambda$run$0`, …).
    pub method: String,
    /// Source file name reported by the JVM (`Foo.java`, `Foo.kt`), when known.
    pub file: Option<String>,
    /// 1-based line number, when known.
    pub line: Option<u32>,
    /// The original line, trimmed.
    pub raw: String,
}

impl StackFrame {
    /// Package of [`Self::class_name`] (`None` for the default package).
    #[must_use]
    pub fn package(&self) -> Option<&str> {
        self.class_name.rsplit_once('.').map(|(pkg, _)| pkg)
    }

    /// Simple name of the top-level class (`Foo` for `com.acme.Foo$Inner`).
    #[must_use]
    pub fn outer_simple_name(&self) -> &str {
        let simple = self
            .class_name
            .rsplit_once('.')
            .map_or(self.class_name.as_str(), |(_, s)| s);
        simple.split('$').next().unwrap_or(simple)
    }

    /// Whether the frame points at a navigable JVM or JS/TS source file with a line number.
    #[must_use]
    pub fn is_navigable(&self) -> bool {
        self.line.is_some()
            && self.file.as_deref().is_some_and(|file| {
                [
                    ".java", ".kt", ".kts", ".groovy", ".scala", ".ts", ".tsx", ".js", ".jsx",
                    ".mjs", ".cjs",
                ]
                .iter()
                .any(|ext| file.ends_with(ext))
            })
    }

    /// Expected source path relative to a source root, e.g. `com/acme/Foo.java` or `src/App.test.tsx`.
    #[must_use]
    pub fn source_path_suffix(&self) -> Option<PathBuf> {
        let file = self.file.as_deref()?;
        if file.contains('/') || file.contains('\\') {
            return Some(PathBuf::from(file));
        }
        let mut path = PathBuf::new();
        if let Some(pkg) = self.package() {
            for segment in pkg.split('.') {
                path.push(segment);
            }
        }
        path.push(file);
        Some(path)
    }

    /// Picks the project file this frame points to among `candidates` (project-relative or
    /// absolute paths).
    ///
    /// A path ending with the package-qualified suffix (`com/acme/Foo.java` or `src/App.test.tsx`)
    /// wins; otherwise a unique file with the same name is accepted (Kotlin files do not have to
    /// follow the package layout). Returns `None` for JDK / library frames.
    pub fn resolve_in<'a, I>(&self, candidates: I) -> Option<&'a Path>
    where
        I: IntoIterator<Item = &'a Path>,
    {
        if !self.is_navigable() {
            return None;
        }
        let suffix = self.source_path_suffix()?;
        let file = self.file.as_deref()?;
        let file_path = Path::new(file);
        let file_name = file_path.file_name();
        let mut by_name = None;
        let mut by_name_count = 0_usize;
        for candidate in candidates {
            if candidate.ends_with(&suffix) {
                return Some(candidate);
            }
            if file_path.is_absolute()
                && !candidate.as_os_str().is_empty()
                && file_path.ends_with(candidate)
            {
                return Some(candidate);
            }
            if file_name.is_some() && candidate.file_name() == file_name {
                by_name = Some(candidate);
                by_name_count += 1;
            }
        }
        (by_name_count == 1).then_some(by_name).flatten()
    }
}

/// Classified line of a stack trace or test output block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceLine {
    /// `at …` frame.
    Frame(StackFrame),
    /// `Caused by: …` header.
    CausedBy(String),
    /// `... 12 more` elision.
    Elided(u32),
    /// Exception header or any other text.
    Text(String),
}

/// Parses one stack frame line such as `\tat com.acme.Foo.bar(Foo.java:42)`,
/// `at Object.<anonymous> (src/App.test.tsx:23:50)`, `at src/App.test.tsx:23:50`, or
/// Vitest's `❯ src/App.test.tsx:24:20`.
///
/// Accepts JVM module prefixes (`java.base/java.lang.Thread.run(Thread.java:1583)`), class-loader
/// prefixes (`app//com.acme.Foo.bar(Foo.java:3)`), `Native Method` and `Unknown Source`.
#[must_use]
pub fn parse_stack_frame(line: &str) -> Option<StackFrame> {
    let raw = line.trim();
    if let Some(frame) = parse_jvm_stack_frame(raw) {
        return Some(frame);
    }
    parse_js_stack_frame(raw)
}

fn parse_jvm_stack_frame(raw: &str) -> Option<StackFrame> {
    let body = raw.strip_prefix("at ")?.trim_start();
    let open = body.find('(')?;
    let close = body.rfind(')')?;
    if close < open {
        return None;
    }
    let qualified = body[..open].trim();
    let location = &body[open + 1..close];
    // `app//com.acme.Foo.bar` or `java.base@21/java.lang.Thread.run`.
    let qualified = qualified.rsplit('/').next().unwrap_or(qualified);
    let (class_name, method) = qualified.rsplit_once('.')?;
    if class_name.is_empty() || method.is_empty() || class_name.contains(char::is_whitespace) {
        return None;
    }
    // If location looks like a JS/TS `path:line:col`, delegate to JS parser.
    if parse_js_location(location).is_some() {
        return None;
    }
    let (file, line_no) = match location.rsplit_once(':') {
        Some((file, number)) => match number.trim().parse::<u32>() {
            Ok(number) => (Some(file.trim()), Some(number)),
            Err(_) => (Some(location.trim()), None),
        },
        None => (Some(location.trim()), None),
    };
    let file = file
        .filter(|f| !f.is_empty() && *f != "Native Method" && *f != "Unknown Source")
        .map(str::to_owned);
    Some(StackFrame {
        class_name: class_name.to_owned(),
        method: method.to_owned(),
        file,
        line: line_no.filter(|n| *n > 0),
        raw: raw.to_owned(),
    })
}

fn parse_js_stack_frame(raw: &str) -> Option<StackFrame> {
    if let Some(rest) = raw.strip_prefix('❯').or_else(|| raw.strip_prefix('>')) {
        let loc = rest.trim();
        let (file, line_no) = parse_js_location(loc)?;
        return Some(StackFrame {
            class_name: String::new(),
            method: String::new(),
            file: Some(file),
            line: Some(line_no),
            raw: raw.to_owned(),
        });
    }

    let body = raw.strip_prefix("at ")?.trim_start();
    if let Some(open) = body.rfind('(')
        && let Some(close) = body.rfind(')')
        && close > open
    {
        let fn_name = body[..open].trim();
        let loc = body[open + 1..close].trim();
        let (file, line_no) = parse_js_location(loc)?;
        return Some(StackFrame {
            class_name: String::new(),
            method: fn_name.to_owned(),
            file: Some(file),
            line: Some(line_no),
            raw: raw.to_owned(),
        });
    }

    let (file, line_no) = parse_js_location(body)?;
    Some(StackFrame {
        class_name: String::new(),
        method: String::new(),
        file: Some(file),
        line: Some(line_no),
        raw: raw.to_owned(),
    })
}

fn parse_js_location(location: &str) -> Option<(String, u32)> {
    let loc = location
        .trim()
        .strip_prefix("file://")
        .unwrap_or_else(|| location.trim());
    let (prefix, last) = loc.rsplit_once(':')?;
    let last_num = last.trim().parse::<u32>().ok()?;
    if last_num == 0 {
        return None;
    }
    // Check `path:line:col` first, then `path:line`.
    if let Some((path_part, line_part)) = prefix.rsplit_once(':')
        && let Ok(line_num) = line_part.trim().parse::<u32>()
        && line_num > 0
        && is_js_source_path(path_part.trim())
    {
        return Some((path_part.trim().to_owned(), line_num));
    }
    if is_js_source_path(prefix.trim()) {
        return Some((prefix.trim().to_owned(), last_num));
    }
    None
}

fn is_js_source_path(path: &str) -> bool {
    !path.is_empty()
        && [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"]
            .iter()
            .any(|ext| path.ends_with(ext))
}

/// Classifies every line of `text` (a stack trace, test failure output or console log).
#[must_use]
pub fn parse_stacktrace(text: &str) -> Vec<TraceLine> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let trimmed = line.trim();
            if let Some(frame) = parse_stack_frame(trimmed) {
                TraceLine::Frame(frame)
            } else if let Some(rest) = trimmed.strip_prefix("Caused by:") {
                TraceLine::CausedBy(rest.trim().to_owned())
            } else if let Some(count) = trimmed
                .strip_prefix("...")
                .and_then(|rest| rest.trim().strip_suffix("more"))
                .and_then(|n| n.trim().parse().ok())
            {
                TraceLine::Elided(count)
            } else {
                TraceLine::Text(line.trim_end().to_owned())
            }
        })
        .collect()
}

/// Returns only the frames of `text`.
#[must_use]
pub fn stack_frames(text: &str) -> Vec<StackFrame> {
    parse_stacktrace(text)
        .into_iter()
        .filter_map(|line| match line {
            TraceLine::Frame(frame) => Some(frame),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "java.lang.AssertionError: Expected IllegalArgumentException
  but no exception was thrown for amount = -15.00
\tat com.kova.shop.OrderService.validate(OrderService.java:84)
\tat com.kova.shop.OrderService.createOrder(OrderService.java:41)
\tat java.base/jdk.internal.reflect.DirectMethodHandleAccessor.invoke(DirectMethodHandleAccessor.java:103)
\tat app//com.kova.shop.OrderServiceTest$Nested.shouldReject(OrderServiceTest.kt:52)
\tat java.base/java.lang.Thread.run(Native Method)
Caused by: java.lang.IllegalStateException: boom
\tat com.kova.shop.Repo.save(Unknown Source)
\t... 12 more
";

    #[test]
    fn parses_project_frames_with_file_and_line() {
        let frame =
            parse_stack_frame("\tat com.kova.shop.OrderService.validate(OrderService.java:84)")
                .unwrap();
        assert_eq!(frame.class_name, "com.kova.shop.OrderService");
        assert_eq!(frame.method, "validate");
        assert_eq!(frame.file.as_deref(), Some("OrderService.java"));
        assert_eq!(frame.line, Some(84));
        assert!(frame.is_navigable());
        assert_eq!(
            frame.source_path_suffix().unwrap(),
            PathBuf::from("com/kova/shop/OrderService.java")
        );
    }

    #[test]
    fn strips_module_and_classloader_prefixes() {
        let frame = parse_stack_frame(
            "at app//com.kova.shop.OrderServiceTest$Nested.shouldReject(OrderServiceTest.kt:52)",
        )
        .unwrap();
        assert_eq!(frame.class_name, "com.kova.shop.OrderServiceTest$Nested");
        assert_eq!(frame.outer_simple_name(), "OrderServiceTest");
        let jdk = parse_stack_frame("at java.base/java.lang.Thread.run(Native Method)").unwrap();
        assert_eq!(jdk.class_name, "java.lang.Thread");
        assert_eq!(jdk.file, None);
        assert!(!jdk.is_navigable());
    }

    #[test]
    fn classifies_trace_lines() {
        let lines = parse_stacktrace(TRACE);
        assert!(
            matches!(&lines[0], TraceLine::Text(t) if t.starts_with("java.lang.AssertionError"))
        );
        assert!(matches!(&lines[2], TraceLine::Frame(f) if f.line == Some(84)));
        assert!(matches!(&lines[7], TraceLine::CausedBy(t) if t.contains("IllegalStateException")));
        assert_eq!(lines.last(), Some(&TraceLine::Elided(12)));
        assert_eq!(stack_frames(TRACE).len(), 6);
    }

    #[test]
    fn rejects_non_frames() {
        assert!(parse_stack_frame("at the end of the day (really)").is_none());
        assert!(parse_stack_frame("expected: <1> but was: <2>").is_none());
        assert!(parse_stack_frame("at Foo(Foo.java:1)").is_none());
    }

    #[test]
    fn resolves_against_project_files() {
        let files = [
            PathBuf::from("src/main/java/com/kova/shop/OrderService.java"),
            PathBuf::from("src/test/kotlin/OrderServiceTest.kt"),
            PathBuf::from("legacy/OrderService.java"),
        ];
        let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        let frame =
            parse_stack_frame("at com.kova.shop.OrderService.validate(OrderService.java:84)")
                .unwrap();
        assert_eq!(frame.resolve_in(paths.iter().copied()), Some(paths[0]));

        let kt = parse_stack_frame("at com.kova.shop.OrderServiceTest.ok(OrderServiceTest.kt:9)")
            .unwrap();
        assert_eq!(kt.resolve_in(paths.iter().copied()), Some(paths[1]));

        let jdk = parse_stack_frame("at java.lang.Thread.run(Thread.java:1583)").unwrap();
        assert_eq!(jdk.resolve_in(paths.iter().copied()), None);
    }

    #[test]
    fn ambiguous_file_name_without_package_match_is_not_resolved() {
        let files = [PathBuf::from("a/Util.java"), PathBuf::from("b/Util.java")];
        let frame = parse_stack_frame("at x.y.Util.run(Util.java:3)").unwrap();
        assert_eq!(frame.resolve_in(files.iter().map(PathBuf::as_path)), None);
    }

    #[test]
    fn parses_and_resolves_js_ts_vitest_jest_and_playwright_frames() {
        let files = [
            PathBuf::from("src/Button.test.tsx"),
            PathBuf::from("e2e/login.spec.ts"),
        ];
        let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();

        let vitest = parse_stack_frame(" ❯ src/Button.test.tsx:24:20").unwrap();
        assert!(vitest.is_navigable());
        assert_eq!(vitest.line, Some(24));
        assert_eq!(vitest.resolve_in(paths.iter().copied()), Some(paths[0]));

        let jest = parse_stack_frame("    at Object.<anonymous> (/repo/src/Button.test.tsx:23:50)")
            .unwrap();
        assert!(jest.is_navigable());
        assert_eq!(jest.line, Some(23));
        assert_eq!(jest.resolve_in(paths.iter().copied()), Some(paths[0]));

        let pw = parse_stack_frame("    at e2e/login.spec.ts:15:30").unwrap();
        assert!(pw.is_navigable());
        assert_eq!(pw.line, Some(15));
        assert_eq!(pw.resolve_in(paths.iter().copied()), Some(paths[1]));
    }
}
