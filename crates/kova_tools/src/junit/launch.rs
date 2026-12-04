//! Build-tool command lines for running `JUnit` targets without a BSP server (`KOVA-040`).
//!
//! The command is only *described* here (headless, no process is spawned); the host runs it and
//! then reads the `TEST-*.xml` reports listed in [`TestCommand::report_dirs`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::junit::xml_report::report_dirs;

/// Build tool driving a build or test run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuildTool {
    /// Gradle (`build.gradle`, `build.gradle.kts`, `settings.gradle*`).
    Gradle,
    /// Maven (`pom.xml`).
    Maven,
    /// Cargo (`Cargo.toml`).
    Cargo,
    /// Node.js package scripts (`package.json`).
    Node,
    /// Flutter SDK project (`pubspec.yaml` declares `flutter`).
    Flutter,
    /// Standalone Dart package (`pubspec.yaml` without Flutter dependency).
    Dart,
}

impl BuildTool {
    /// Detects the build tool of `project_root` (`Flutter` / `Dart` > Gradle > Maven > Cargo > Node).
    #[must_use]
    pub fn detect(project_root: &Path) -> Option<Self> {
        if let Ok(pubspec) = std::fs::read_to_string(project_root.join("pubspec.yaml")) {
            return Some(if pubspec_uses_flutter(&pubspec) {
                Self::Flutter
            } else {
                Self::Dart
            });
        }
        if project_root.join("package.json").is_file() {
            return Some(Self::Node);
        }
        let gradle = [
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
        ];
        if gradle.iter().any(|f| project_root.join(f).is_file()) {
            Some(Self::Gradle)
        } else if project_root.join("pom.xml").is_file() {
            Some(Self::Maven)
        } else if project_root.join("Cargo.toml").is_file() {
            Some(Self::Cargo)
        } else {
            None
        }
    }

    /// Display name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Gradle => "Gradle",
            Self::Maven => "Maven",
            Self::Cargo => "Cargo",
            Self::Node => "Node.js",
            Self::Flutter => "Flutter",
            Self::Dart => "Dart",
        }
    }
}

/// A fully described project compile/build process (`Build Project`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildCommand {
    /// Build tool.
    pub tool: BuildTool,
    /// Executable (`./gradlew`, `gradle`, `./mvnw`, `mvn`, `cargo`).
    pub program: PathBuf,
    /// Arguments.
    pub args: Vec<String>,
    /// Working directory.
    pub working_dir: PathBuf,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
}

impl BuildCommand {
    /// Shell-like rendering for the run console.
    #[must_use]
    pub fn display(&self) -> String {
        format_command_display(&self.program, &self.args)
    }
}

/// A fully described test process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestCommand {
    /// Build tool.
    pub tool: BuildTool,
    /// Executable (`./gradlew`, `gradle`, `./mvnw`, `mvn`, `cargo`).
    pub program: PathBuf,
    /// Arguments.
    pub args: Vec<String>,
    /// Working directory.
    pub working_dir: PathBuf,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
    /// Directories holding the `TEST-*.xml` reports after the run.
    pub report_dirs: Vec<PathBuf>,
}

impl TestCommand {
    /// Shell-like rendering for the run console.
    #[must_use]
    pub fn display(&self) -> String {
        format_command_display(&self.program, &self.args)
    }
}

fn format_command_display(program: &Path, args: &[String]) -> String {
    let mut out = program.display().to_string();
    for arg in args {
        out.push(' ');
        if arg.contains(' ') {
            out.push('\'');
            out.push_str(arg);
            out.push('\'');
        } else {
            out.push_str(arg);
        }
    }
    out
}

fn resolve_tool_wrapper(project_root: &Path, unix: &str, windows: &str, global: &str) -> PathBuf {
    let name = if cfg!(windows) { windows } else { unix };
    let local = project_root.join(name);
    if local.is_file() {
        local
    } else {
        PathBuf::from(global)
    }
}

/// Builds the compile command (`Build Project`, `Cmd+F9`) for `tool` in `project_root`.
#[must_use]
pub fn build_compile_command(
    tool: BuildTool,
    project_root: &Path,
    env: &BTreeMap<String, String>,
) -> Option<BuildCommand> {
    let (program, args) = match tool {
        BuildTool::Gradle => (
            resolve_tool_wrapper(project_root, "gradlew", "gradlew.bat", "gradle"),
            vec![
                "classes".to_owned(),
                "testClasses".to_owned(),
                "--console=plain".to_owned(),
            ],
        ),
        BuildTool::Maven => (
            resolve_tool_wrapper(project_root, "mvnw", "mvnw.cmd", "mvn"),
            vec!["test-compile".to_owned(), "-B".to_owned()],
        ),
        BuildTool::Cargo => (
            PathBuf::from("cargo"),
            vec![
                "build".to_owned(),
                "--all-targets".to_owned(),
                "--message-format=json".to_owned(),
            ],
        ),
        BuildTool::Node => {
            let package = std::fs::read_to_string(project_root.join("package.json")).ok()?;
            let manifest: serde_json::Value = serde_json::from_str(&package).ok()?;
            manifest
                .get("scripts")
                .and_then(|scripts| scripts.get("build"))
                .and_then(serde_json::Value::as_str)
                .filter(|script| !script.trim().is_empty())?;
            (
                node_package_manager(project_root),
                vec!["run".to_owned(), "build".to_owned()],
            )
        }
        BuildTool::Flutter => (PathBuf::from("flutter"), vec!["analyze".to_owned()]),
        BuildTool::Dart => (PathBuf::from("dart"), vec!["analyze".to_owned()]),
    };
    Some(BuildCommand {
        tool,
        program,
        args,
        working_dir: project_root.to_path_buf(),
        env: env.clone(),
    })
}

/// Formats a `JUnit` or `Spock` test target (`Class`, `Class#method`, `Outer$Inner#method`, or
/// `pkg.*`) into a Gradle `--tests` filter without corrupting `$` or `#` inside Spock method names.
#[must_use]
pub fn format_gradle_test_filter(target: &str) -> String {
    if let Some((class_part, method_part)) = target.split_once('#')
        && !method_part.is_empty()
    {
        format!("{}.{method_part}", class_part.replace('$', "."))
    } else {
        target.replace('$', ".")
    }
}

/// Formats a test target (`Class`, `Class#method`, or package pattern `pkg.*`) for Maven Surefire
/// `-Dtest=...`.
#[must_use]
pub fn format_maven_test_filter(target: &str) -> String {
    if !target.contains('#')
        && let Some(pkg) = target.strip_suffix(".*")
    {
        return format!("{}/**", pkg.replace('.', "/"));
    }
    target.to_owned()
}

/// Builds the command running `targets` (`Class`, `Class#method`, `pkg.*`; empty = all tests).
///
/// Gradle uses `test --tests 'Class.method' --console=plain`; Maven uses
/// `test -Dtest=Class#method,Other -Dsurefire.failIfNoSpecifiedTests=false -B` so a filter
/// that matches nothing in one module does not fail the reactor; Cargo uses `cargo test
/// [--workspace] --no-fail-fast [<filter> ...]` (`--workspace` when running every test). The
/// project wrapper (`gradlew` / `mvnw`) is preferred over a global installation.
#[must_use]
pub fn build_test_command(
    tool: BuildTool,
    project_root: &Path,
    targets: &[String],
    vm_options: &[String],
    env: &BTreeMap<String, String>,
) -> TestCommand {
    let mut args = Vec::new();
    let (program, reports) = match tool {
        BuildTool::Gradle => {
            args.push("test".to_owned());
            for target in targets {
                args.push("--tests".to_owned());
                args.push(format_gradle_test_filter(target));
            }
            if !vm_options.is_empty() {
                args.push(format!("-Dorg.gradle.jvmargs={}", vm_options.join(" ")));
            }
            args.push("--continue".to_owned());
            args.push("--console=plain".to_owned());
            (
                resolve_tool_wrapper(project_root, "gradlew", "gradlew.bat", "gradle"),
                report_dirs(project_root),
            )
        }
        BuildTool::Maven => {
            args.push("test".to_owned());
            if !targets.is_empty() {
                let formatted: Vec<String> = targets
                    .iter()
                    .map(|t| format_maven_test_filter(t))
                    .collect();
                args.push(format!("-Dtest={}", formatted.join(",")));
                args.push("-Dsurefire.failIfNoSpecifiedTests=false".to_owned());
            }
            if !vm_options.is_empty() {
                args.push(format!("-DargLine={}", vm_options.join(" ")));
            }
            args.push("-B".to_owned());
            (
                resolve_tool_wrapper(project_root, "mvnw", "mvnw.cmd", "mvn"),
                report_dirs(project_root),
            )
        }
        BuildTool::Cargo => {
            args.push("test".to_owned());
            if targets.is_empty() {
                args.push("--workspace".to_owned());
            }
            args.push("--no-fail-fast".to_owned());
            for target in targets {
                let filter = target.replace(['#', '$'], "::");
                if !filter.is_empty() {
                    args.push(filter);
                }
            }
            (PathBuf::from("cargo"), Vec::new())
        }
        BuildTool::Node => {
            args.push("test".to_owned());
            if !targets.is_empty() {
                args.push("--".to_owned());
                args.extend(targets.iter().cloned());
            }
            (node_package_manager(project_root), Vec::new())
        }
        BuildTool::Flutter => {
            args.extend([
                "test".to_owned(),
                "--reporter".to_owned(),
                "expanded".to_owned(),
            ]);
            for target in targets {
                args.extend(["--plain-name".to_owned(), target.clone()]);
            }
            (PathBuf::from("flutter"), Vec::new())
        }
        BuildTool::Dart => {
            args.extend([
                "test".to_owned(),
                "--reporter".to_owned(),
                "expanded".to_owned(),
            ]);
            for target in targets {
                args.extend(["--name".to_owned(), target.clone()]);
            }
            (PathBuf::from("dart"), Vec::new())
        }
    };
    TestCommand {
        tool,
        program,
        args,
        working_dir: project_root.to_path_buf(),
        env: env.clone(),
        report_dirs: reports,
    }
}

/// Selects a Node package manager using the project lockfile, with npm as the default.
#[must_use]
pub fn node_package_manager(project_root: &Path) -> PathBuf {
    if project_root.join("pnpm-lock.yaml").is_file() {
        PathBuf::from("pnpm")
    } else if project_root.join("yarn.lock").is_file() {
        PathBuf::from("yarn")
    } else if project_root.join("bun.lock").is_file() || project_root.join("bun.lockb").is_file() {
        PathBuf::from("bun")
    } else {
        PathBuf::from("npm")
    }
}

fn pubspec_uses_flutter(contents: &str) -> bool {
    let mut in_dependencies = false;
    for line in contents.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.chars().next().is_some_and(char::is_whitespace) {
            if in_dependencies && line.trim_start().starts_with("flutter:") {
                return true;
            }
        } else {
            in_dependencies = matches!(line.trim_end(), "dependencies:" | "dev_dependencies:");
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_gradle_maven_and_cargo_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(BuildTool::detect(tmp.path()), None);
        std::fs::write(
            tmp.path().join("pubspec.yaml"),
            "name: package\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        assert_eq!(BuildTool::detect(tmp.path()), Some(BuildTool::Flutter));
        std::fs::write(
            tmp.path().join("pubspec.yaml"),
            "name: package\ndependencies:\n  http: ^1.0.0\n",
        )
        .unwrap();
        assert_eq!(BuildTool::detect(tmp.path()), Some(BuildTool::Dart));
        std::fs::remove_file(tmp.path().join("pubspec.yaml")).unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        assert_eq!(BuildTool::detect(tmp.path()), Some(BuildTool::Cargo));
        std::fs::write(tmp.path().join("pom.xml"), "<project/>").unwrap();
        assert_eq!(BuildTool::detect(tmp.path()), Some(BuildTool::Maven));
        std::fs::write(tmp.path().join("build.gradle.kts"), "").unwrap();
        assert_eq!(BuildTool::detect(tmp.path()), Some(BuildTool::Gradle));
    }

    #[test]
    fn detects_node_project_and_prefers_lockfiles() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("package.json"), "{}").unwrap();
        assert_eq!(BuildTool::detect(tmp.path()), Some(BuildTool::Node));
        assert_eq!(node_package_manager(tmp.path()), PathBuf::from("npm"));
        std::fs::write(tmp.path().join("bun.lock"), "").unwrap();
        std::fs::write(tmp.path().join("yarn.lock"), "").unwrap();
        std::fs::write(tmp.path().join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(node_package_manager(tmp.path()), PathBuf::from("pnpm"));
        std::fs::remove_file(tmp.path().join("pnpm-lock.yaml")).unwrap();
        assert_eq!(node_package_manager(tmp.path()), PathBuf::from("yarn"));
        std::fs::remove_file(tmp.path().join("yarn.lock")).unwrap();
        assert_eq!(node_package_manager(tmp.path()), PathBuf::from("bun"));
    }

    #[test]
    fn node_test_command_uses_selected_package_manager() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("package.json"), "{}").unwrap();
        std::fs::write(tmp.path().join("pnpm-lock.yaml"), "").unwrap();

        let command = build_test_command(BuildTool::Node, tmp.path(), &[], &[], &BTreeMap::new());

        assert_eq!(command.program, PathBuf::from("pnpm"));
        assert_eq!(command.args, ["test"]);
        assert_eq!(command.report_dirs, Vec::<PathBuf>::new());
    }

    #[test]
    fn node_build_command_runs_build_script_with_selected_package_manager() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"build":"vite build"}}"#,
        )
        .unwrap();
        let cases = [
            ("package-lock.json", "npm"),
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
        ];
        for (lockfile, expected_program) in cases {
            for (other_lockfile, _) in cases {
                let path = tmp.path().join(other_lockfile);
                if path.exists() {
                    std::fs::remove_file(path).unwrap();
                }
            }
            std::fs::write(tmp.path().join(lockfile), "").unwrap();
            let command = build_compile_command(BuildTool::Node, tmp.path(), &BTreeMap::new())
                .expect("Node build script should produce a command");
            assert_eq!(command.program, PathBuf::from(expected_program));
            assert_eq!(command.args, ["run", "build"]);
        }
    }

    #[test]
    fn node_build_command_without_build_script_does_not_install_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"dev":"vite"}}"#,
        )
        .unwrap();
        assert!(build_compile_command(BuildTool::Node, tmp.path(), &BTreeMap::new()).is_none());
    }

    #[test]
    fn gradle_single_method_uses_tests_filter_and_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("gradlew"), "#!/bin/sh").unwrap();
        let cmd = build_test_command(
            BuildTool::Gradle,
            tmp.path(),
            &[
                "com.kova.OrderTest#creates".to_owned(),
                "com.kova.Outer$Inner".to_owned(),
            ],
            &[],
            &BTreeMap::new(),
        );
        assert_eq!(cmd.program, tmp.path().join("gradlew"));
        assert_eq!(
            cmd.args,
            vec![
                "test",
                "--tests",
                "com.kova.OrderTest.creates",
                "--tests",
                "com.kova.Outer.Inner",
                "--continue",
                "--console=plain",
            ]
        );
        assert!(
            cmd.report_dirs
                .contains(&tmp.path().join("build/test-results/test"))
        );
    }

    #[test]
    fn maven_single_method_uses_dtest_and_global_mvn() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = build_test_command(
            BuildTool::Maven,
            tmp.path(),
            &["com.kova.OrderTest#creates".to_owned()],
            &["-Xmx1G".to_owned()],
            &BTreeMap::new(),
        );
        assert_eq!(cmd.program, PathBuf::from("mvn"));
        assert_eq!(
            cmd.args,
            vec![
                "test",
                "-Dtest=com.kova.OrderTest#creates",
                "-Dsurefire.failIfNoSpecifiedTests=false",
                "-DargLine=-Xmx1G",
                "-B",
            ]
        );
        assert!(cmd.display().starts_with("mvn test -Dtest="));
    }

    #[test]
    fn build_compile_and_cargo_test_commands_match_expected_flags() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("gradlew"), "").unwrap();
        let gradle = build_compile_command(BuildTool::Gradle, tmp.path(), &BTreeMap::new())
            .expect("Gradle command");
        assert_eq!(gradle.program, tmp.path().join("gradlew"));
        assert_eq!(
            gradle.args,
            vec!["classes", "testClasses", "--console=plain"]
        );

        let maven = build_compile_command(BuildTool::Maven, tmp.path(), &BTreeMap::new())
            .expect("Maven command");
        assert_eq!(maven.program, PathBuf::from("mvn"));
        assert_eq!(maven.args, vec!["test-compile", "-B"]);

        let cargo_build = build_compile_command(BuildTool::Cargo, tmp.path(), &BTreeMap::new())
            .expect("Cargo command");
        assert_eq!(cargo_build.program, PathBuf::from("cargo"));
        assert_eq!(
            cargo_build.args,
            vec!["build", "--all-targets", "--message-format=json"]
        );

        let cargo_test = build_test_command(
            BuildTool::Cargo,
            tmp.path(),
            &["suite::tests#it_works".to_owned()],
            &[],
            &BTreeMap::new(),
        );
        assert_eq!(cargo_test.program, PathBuf::from("cargo"));
        assert_eq!(
            cargo_test.args,
            vec!["test", "--no-fail-fast", "suite::tests::it_works"]
        );
        assert_eq!(cargo_test.report_dirs, Vec::<PathBuf>::new());

        let cargo_all =
            build_test_command(BuildTool::Cargo, tmp.path(), &[], &[], &BTreeMap::new());
        assert_eq!(
            cargo_all.args,
            vec!["test", "--workspace", "--no-fail-fast"]
        );

        let flutter = build_test_command(
            BuildTool::Flutter,
            tmp.path(),
            &["renders counter".to_owned()],
            &[],
            &BTreeMap::new(),
        );
        assert_eq!(flutter.program, PathBuf::from("flutter"));
        assert_eq!(
            flutter.args,
            vec![
                "test",
                "--reporter",
                "expanded",
                "--plain-name",
                "renders counter"
            ]
        );

        let dart = build_test_command(
            BuildTool::Dart,
            tmp.path(),
            &["loads data".to_owned()],
            &[],
            &BTreeMap::new(),
        );
        assert_eq!(dart.program, PathBuf::from("dart"));
        assert_eq!(
            dart.args,
            vec!["test", "--reporter", "expanded", "--name", "loads data"]
        );
    }

    #[test]
    fn gradle_and_maven_preserve_spock_method_names_and_package_patterns() {
        let tmp = tempfile::tempdir().unwrap();
        let gradle = build_test_command(
            BuildTool::Gradle,
            tmp.path(),
            &[
                "com.example.OrderSpec#should cost $10 (#1)".to_owned(),
                "com.example.Outer$InnerSpec#handles spaces".to_owned(),
                "com.example.orders.*".to_owned(),
            ],
            &[],
            &BTreeMap::new(),
        );
        assert_eq!(
            gradle.args,
            vec![
                "test",
                "--tests",
                "com.example.OrderSpec.should cost $10 (#1)",
                "--tests",
                "com.example.Outer.InnerSpec.handles spaces",
                "--tests",
                "com.example.orders.*",
                "--continue",
                "--console=plain",
            ]
        );
        assert!(
            gradle
                .display()
                .contains("--tests 'com.example.OrderSpec.should cost $10 (#1)'")
        );

        let maven = build_test_command(
            BuildTool::Maven,
            tmp.path(),
            &[
                "com.example.OrderSpec#should cost $10 (#1)".to_owned(),
                "com.example.orders.*".to_owned(),
            ],
            &[],
            &BTreeMap::new(),
        );
        assert_eq!(
            maven.args,
            vec![
                "test",
                "-Dtest=com.example.OrderSpec#should cost $10 (#1),com/example/orders/**",
                "-Dsurefire.failIfNoSpecifiedTests=false",
                "-B",
            ]
        );
    }
}
