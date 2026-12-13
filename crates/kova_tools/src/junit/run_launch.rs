//! Default project run (`▶`, `KOVA-083`): detects *how* to start the project in `project_root`
//! (Flutter, Dart, Spring Boot, Quarkus, Gradle `application`, a plain `main` class, or
//! `cargo run`) and describes the process(es) as a [`RunPlan`].
//!
//! Detection is purely textual and spawn-free (build files and sources are scanned with
//! `contains`-style markers, comment lines are skipped), so it is unit-testable on a tempdir.
//! The host resolves `JAVA_HOME` / `PATH` and spawns the steps.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::junit::launch::BuildTool;
use crate::junit::model::OutputStream;

/// What kind of application the [`RunPlan`] starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunKind {
    /// Spring Boot (`bootRun` / `spring-boot:run`).
    SpringBoot,
    /// Quarkus dev mode (`quarkusDev` / `quarkus:dev`).
    Quarkus,
    /// Gradle `application` plugin (`run`).
    Application,
    /// A detected `main` class (Gradle `java -cp`, Maven `exec:java`).
    MainClass,
    /// `cargo run`.
    Cargo,
    /// Node package `dev` or `start` script.
    Node,
    /// `flutter run`.
    Flutter,
    /// `dart run`.
    Dart,
}

impl RunKind {
    /// Display name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SpringBoot => "Spring Boot",
            Self::Quarkus => "Quarkus",
            Self::Application => "Application",
            Self::MainClass => "Main Class",
            Self::Cargo => "Cargo",
            Self::Node => "Node.js",
            Self::Flutter => "Flutter",
            Self::Dart => "Dart",
        }
    }
}

/// One process of a [`RunPlan`] (most plans have a single step; a Gradle plain `main` class
/// first runs `classes`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStep {
    /// Executable (`./gradlew`, `gradle`, `./mvnw`, `mvn`, `cargo`, `java`).
    pub program: PathBuf,
    /// Arguments.
    pub args: Vec<String>,
    /// Whether this is the build tool itself (so a missing wrapper / tool is reported as such).
    pub is_build_tool: bool,
}

impl RunStep {
    /// Shell-like rendering for the run console (`$ <command>`).
    #[must_use]
    pub fn display(&self) -> String {
        let mut out = self.program.display().to_string();
        for arg in &self.args {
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
}

/// A fully described default project run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPlan {
    /// Build tool used.
    pub tool: BuildTool,
    /// Application kind.
    pub kind: RunKind,
    /// Processes run in order; the last one is the application.
    pub steps: Vec<RunStep>,
    /// Working directory.
    pub cwd: PathBuf,
    /// Extra environment variables (the host adds `JAVA_HOME` / `PATH`).
    pub env: BTreeMap<String, String>,
    /// Titlebar / run panel label (`Spring Boot`, `Quarkus`, `Cargo`, main class simple name…).
    pub label: String,
    /// Informational lines printed before the command (e.g. `Detected Gradle+Maven, using Gradle`).
    pub notes: Vec<String>,
}

impl RunPlan {
    /// Rendering of the application step (`./gradlew bootRun --console=plain`).
    #[must_use]
    pub fn display(&self) -> String {
        self.steps.last().map(RunStep::display).unwrap_or_default()
    }
}

/// Why no [`RunPlan`] could be detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunPlanError {
    /// No supported build manifest in the project root.
    NoBuildSystem,
    /// Several `main` classes and no `kova.toml` choice.
    AmbiguousMain(Vec<String>),
    /// No runnable `main` class / binary found.
    NoMainClass,
}

impl fmt::Display for RunPlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBuildSystem => f.write_str(
                "No supported build manifest found in the project root: nothing to run.",
            ),
            Self::AmbiguousMain(candidates) => write!(
                f,
                "Several main classes found ({}): add a `java_main` run configuration with \
                 `main_class` to kova.toml to choose one.",
                candidates.join(", ")
            ),
            Self::NoMainClass => f.write_str(
                "No runnable entry point found (Spring Boot / Quarkus / `application` plugin / \
                 `main` method / Cargo binary).",
            ),
        }
    }
}

impl std::error::Error for RunPlanError {}

/// Streaming event of a default project run, reported by the host executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    /// The run started (`label` is shown in the *Run* panel status).
    Started {
        /// Human-readable label.
        label: String,
    },
    /// One `stdout` / `stderr` line (or a host console line).
    Line {
        /// Output stream.
        stream: OutputStream,
        /// Line text.
        text: String,
    },
    /// The process exited (or could not start).
    Finished {
        /// Exit code (`None` when killed by a signal or never started).
        exit_code: Option<i32>,
        /// Optional error message.
        message: Option<String>,
    },
}

/// Detects the default run of `project_root`.
///
/// `build_tool_override` comes from `kova.toml` `build_tool`; `main_class_override` from a
/// `kova.toml` `application` run configuration (used when several `main` classes exist).
///
/// # Errors
/// See [`RunPlanError`].
pub fn detect_run_plan(
    project_root: &Path,
    build_tool_override: Option<BuildTool>,
    main_class_override: Option<&str>,
) -> Result<RunPlan, RunPlanError> {
    detect_run_plan_with_port_offset(project_root, build_tool_override, main_class_override, None)
}

/// Detects the default run of `project_root`, optionally applying a linked-worktree `port_offset`
/// for Node.js/React dev server scripts (`KOVA-128`).
///
/// # Errors
/// See [`RunPlanError`].
pub fn detect_run_plan_with_port_offset(
    project_root: &Path,
    build_tool_override: Option<BuildTool>,
    main_class_override: Option<&str>,
    port_offset: Option<u16>,
) -> Result<RunPlan, RunPlanError> {
    let mut notes = Vec::new();
    let tool = if let Some(tool) = build_tool_override {
        tool
    } else {
        let tool = BuildTool::detect(project_root).ok_or(RunPlanError::NoBuildSystem)?;
        if tool == BuildTool::Gradle && project_root.join("pom.xml").is_file() {
            notes.push("Detected Gradle+Maven, using Gradle".to_owned());
        }
        tool
    };
    let mut plan = match tool {
        BuildTool::Gradle => gradle_plan(project_root, main_class_override)?,
        BuildTool::Maven => maven_plan(project_root, main_class_override)?,
        BuildTool::Cargo => cargo_plan(project_root)?,
        BuildTool::Node => node_plan(project_root, port_offset)?,
        BuildTool::Flutter => dart_plan(
            project_root,
            BuildTool::Flutter,
            RunKind::Flutter,
            "flutter",
        ),
        BuildTool::Dart => dart_plan(project_root, BuildTool::Dart, RunKind::Dart, "dart"),
    };
    notes.append(&mut plan.notes);
    plan.notes = notes;
    Ok(plan)
}

/// Builds a [`RunPlan`] for a specific `package.json` script (such as `"dev"`, `"start"`,
/// `"preview"`, or `"build"`), injecting worktree `PORT` / `--port` when `port_offset` is
/// non-zero on dev server scripts (`KOVA-128`).
///
/// # Errors
/// Returns [`RunPlanError::NoMainClass`] when `package.json` is missing or does not declare
/// `script_name`.
pub fn node_script_run_plan(
    root: &Path,
    script_name: &str,
    port_offset: Option<u16>,
) -> Result<RunPlan, RunPlanError> {
    let scripts = kova_core::parse_package_json_scripts(root);
    let script = scripts
        .iter()
        .find(|entry| entry.name == script_name)
        .ok_or(RunPlanError::NoMainClass)?;
    let launch =
        kova_core::build_node_script_launch(root, &script.name, Some(&script.command), port_offset);
    let label = format!("{} {}", launch.command.program.display(), script.name);
    let mut run_plan = plan(
        BuildTool::Node,
        RunKind::Node,
        vec![RunStep {
            program: launch.command.program,
            args: launch.command.args,
            is_build_tool: true,
        }],
        root,
        &label,
    );
    run_plan.env = launch.env;
    Ok(run_plan)
}

/// Cheap, source-scan-free label of the default run (`Spring Boot`, `Quarkus`, `Application`,
/// `Cargo`, `Gradle`, `Maven`), for the titlebar.
#[must_use]
pub fn detect_run_label(project_root: &Path, build_tool_override: Option<BuildTool>) -> String {
    let Some(tool) = build_tool_override.or_else(|| BuildTool::detect(project_root)) else {
        return String::new();
    };
    let kind = match tool {
        BuildTool::Gradle => gradle_kind(&gradle_build_text(project_root)),
        BuildTool::Maven => maven_kind(&maven_build_text(project_root)),
        BuildTool::Cargo => Some(RunKind::Cargo),
        BuildTool::Node => Some(RunKind::Node),
        BuildTool::Flutter => Some(RunKind::Flutter),
        BuildTool::Dart => Some(RunKind::Dart),
    };
    kind.map_or_else(|| tool.label().to_owned(), |k| k.label().to_owned())
}

// ------------------------------------------------------------------------------------------
// Gradle / Maven
// ------------------------------------------------------------------------------------------

fn wrapper(project_root: &Path, unix: &str, windows: &str, global: &str) -> PathBuf {
    let name = if cfg!(windows) { windows } else { unix };
    let local = project_root.join(name);
    if local.is_file() {
        local
    } else {
        PathBuf::from(global)
    }
}

/// Reads `path` without comment lines (`//`, `#`, `/*`, `*`, `<!--`).
fn read_code(path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    text.lines()
        .filter(|line| {
            let t = line.trim_start();
            !(t.starts_with("//")
                || t.starts_with('#')
                || t.starts_with("/*")
                || t.starts_with('*')
                || t.starts_with("<!--"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Sorted first-level subdirectories of `root` holding one of `markers`.
fn submodules(root: &Path, markers: &[&str]) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && markers.iter().any(|m| p.join(m).is_file()))
        .collect();
    dirs.sort();
    dirs
}

const GRADLE_BUILD_FILES: [&str; 2] = ["build.gradle", "build.gradle.kts"];

fn gradle_build_text(dir: &Path) -> String {
    let mut text = String::new();
    for file in [
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
        "gradle/libs.versions.toml",
    ] {
        text.push_str(&read_code(&dir.join(file)));
        text.push('\n');
    }
    text
}

fn gradle_kind(text: &str) -> Option<RunKind> {
    if text.contains("org.springframework.boot") {
        Some(RunKind::SpringBoot)
    } else if text.contains("io.quarkus") {
        Some(RunKind::Quarkus)
    } else if has_gradle_application_plugin(text) {
        Some(RunKind::Application)
    } else {
        None
    }
}

fn has_gradle_application_plugin(text: &str) -> bool {
    text.contains("id 'application'")
        || text.contains("id \"application\"")
        || text.contains("id(\"application\")")
        || text.contains("plugin: 'application'")
        || text.contains("plugin: \"application\"")
        || text.lines().any(|l| l.trim() == "application")
}

fn gradle_plan(root: &Path, main_override: Option<&str>) -> Result<RunPlan, RunPlanError> {
    let program = wrapper(root, "gradlew", "gradlew.bat", "gradle");
    let tool_step = |args: Vec<String>| RunStep {
        program: program.clone(),
        args,
        is_build_tool: true,
    };
    // Root build first, then the first submodule carrying a runnable plugin.
    let mut candidates = vec![(root.to_path_buf(), gradle_build_text(root))];
    for module in submodules(root, &GRADLE_BUILD_FILES) {
        let text = gradle_build_text(&module);
        candidates.push((module, text));
    }
    for (dir, text) in &candidates {
        let Some(kind) = gradle_kind(text) else {
            continue;
        };
        let task = match kind {
            RunKind::SpringBoot => "bootRun",
            RunKind::Quarkus => "quarkusDev",
            _ => "run",
        };
        let mut args = vec![gradle_task_path(root, dir, task)];
        if kind == RunKind::Quarkus {
            args.push("-Dquarkus.console.enabled=false".to_owned());
        }
        args.push("--console=plain".to_owned());
        return Ok(plan(
            BuildTool::Gradle,
            kind,
            vec![tool_step(args)],
            root,
            kind.label(),
        ));
    }

    // No runnable plugin: plain `main` class → `gradle classes` + `java -cp <classes> Main`.
    let (module, main) = find_main_in_modules(root, &GRADLE_BUILD_FILES, main_override)?;
    let classes_dirs = [
        "build/classes/java/main",
        "build/classes/kotlin/main",
        "build/classes/groovy/main",
        "build/resources/main",
    ];
    let sep = if cfg!(windows) { ";" } else { ":" };
    let classpath = classes_dirs
        .iter()
        .map(|d| module.join(d).display().to_string())
        .collect::<Vec<_>>()
        .join(sep);
    let compile = tool_step(vec![
        gradle_task_path(root, &module, "classes"),
        "--console=plain".to_owned(),
    ]);
    let java = RunStep {
        program: PathBuf::from("java"),
        args: vec!["-cp".to_owned(), classpath, main.clone()],
        is_build_tool: false,
    };
    let mut plan = plan(
        BuildTool::Gradle,
        RunKind::MainClass,
        vec![compile, java],
        root,
        simple_name(&main),
    );
    plan.notes.push(
        "Plain main class: running compiled classes without dependency jars (apply the \
         `application` plugin to run with the full runtime classpath)"
            .to_owned(),
    );
    Ok(plan)
}

fn gradle_task_path(root: &Path, module: &Path, task: &str) -> String {
    match module.strip_prefix(root) {
        Ok(rel) if !rel.as_os_str().is_empty() => {
            let parts: Vec<String> = rel
                .components()
                .filter_map(|c| c.as_os_str().to_str().map(str::to_owned))
                .collect();
            format!(":{}:{task}", parts.join(":"))
        }
        _ => task.to_owned(),
    }
}

fn maven_build_text(dir: &Path) -> String {
    read_code(&dir.join("pom.xml"))
}

fn maven_kind(text: &str) -> Option<RunKind> {
    if text.contains("spring-boot-maven-plugin") || text.contains("spring-boot-starter-parent") {
        Some(RunKind::SpringBoot)
    } else if text.contains("quarkus-maven-plugin") {
        Some(RunKind::Quarkus)
    } else {
        None
    }
}

fn maven_plan(root: &Path, main_override: Option<&str>) -> Result<RunPlan, RunPlanError> {
    let program = wrapper(root, "mvnw", "mvnw.cmd", "mvn");
    let tool_step = |args: Vec<String>| RunStep {
        program: program.clone(),
        args,
        is_build_tool: true,
    };
    let mut modules = vec![root.to_path_buf()];
    modules.extend(submodules(root, &["pom.xml"]));
    for (index, dir) in modules.iter().enumerate() {
        let Some(kind) = maven_kind(&maven_build_text(dir)) else {
            continue;
        };
        // A root parent that only manages the plugin defers to the module declaring it.
        if index == 0 && modules.len() > 1 && !has_maven_sources(dir) {
            if let Some(module) = modules[1..]
                .iter()
                .find(|m| maven_kind(&maven_build_text(m)) == Some(kind))
            {
                return Ok(maven_goal_plan(root, module, kind, &tool_step));
            }
        }
        return Ok(maven_goal_plan(root, dir, kind, &tool_step));
    }
    let (module, main) = find_main_in_modules(root, &["pom.xml"], main_override)?;
    let mut args = Vec::new();
    push_maven_module(root, &module, &mut args);
    args.extend([
        "compile".to_owned(),
        "exec:java".to_owned(),
        format!("-Dexec.mainClass={main}"),
        "-B".to_owned(),
    ]);
    Ok(plan(
        BuildTool::Maven,
        RunKind::MainClass,
        vec![tool_step(args)],
        root,
        simple_name(&main),
    ))
}

fn has_maven_sources(dir: &Path) -> bool {
    dir.join("src/main").is_dir()
}

fn push_maven_module(root: &Path, module: &Path, args: &mut Vec<String>) {
    if let Ok(rel) = module.strip_prefix(root)
        && !rel.as_os_str().is_empty()
    {
        args.push("-pl".to_owned());
        args.push(rel.display().to_string());
        args.push("-am".to_owned());
    }
}

fn maven_goal_plan(
    root: &Path,
    module: &Path,
    kind: RunKind,
    tool_step: &dyn Fn(Vec<String>) -> RunStep,
) -> RunPlan {
    let mut args = Vec::new();
    push_maven_module(root, module, &mut args);
    match kind {
        RunKind::Quarkus => {
            args.push("quarkus:dev".to_owned());
            args.push("-Dquarkus.console.enabled=false".to_owned());
        }
        _ => args.push("spring-boot:run".to_owned()),
    }
    args.push("-B".to_owned());
    plan(
        BuildTool::Maven,
        kind,
        vec![tool_step(args)],
        root,
        kind.label(),
    )
}

fn plan(tool: BuildTool, kind: RunKind, steps: Vec<RunStep>, root: &Path, label: &str) -> RunPlan {
    RunPlan {
        tool,
        kind,
        steps,
        cwd: root.to_path_buf(),
        env: BTreeMap::new(),
        label: label.to_owned(),
        notes: Vec::new(),
    }
}

fn simple_name(fqcn: &str) -> &str {
    fqcn.rsplit('.').next().unwrap_or(fqcn)
}

// ------------------------------------------------------------------------------------------
// Main class scan
// ------------------------------------------------------------------------------------------

/// A `main` class found in `src/main/{java,kotlin,groovy}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainClassCandidate {
    /// Fully qualified class name (Kotlin top-level `main` in `App.kt` → `pkg.AppKt`).
    pub fqcn: String,
    /// Whether the class is annotated `@SpringBootApplication`.
    pub spring_boot: bool,
}

/// Scans `module/src/main/{java,kotlin,groovy}` for `main` classes (sorted by FQCN).
#[must_use]
pub fn scan_main_classes(module: &Path) -> Vec<MainClassCandidate> {
    let mut out = Vec::new();
    for lang in ["java", "kotlin", "groovy"] {
        let dir = module.join("src/main").join(lang);
        if dir.is_dir() {
            scan_dir(&dir, &mut out, 0);
        }
    }
    out.sort_by(|a, b| a.fqcn.cmp(&b.fqcn));
    out.dedup_by(|a, b| a.fqcn == b.fqcn);
    out
}

const MAX_SCAN_DEPTH: usize = 24;

fn scan_dir(dir: &Path, out: &mut Vec<MainClassCandidate>, depth: usize) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            scan_dir(&path, out, depth + 1);
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !matches!(ext, "java" | "kt" | "groovy") {
            continue;
        }
        if let Some(candidate) = main_class_of(&path, ext) {
            out.push(candidate);
        }
    }
}

fn main_class_of(path: &Path, ext: &str) -> Option<MainClassCandidate> {
    let code = read_code(path);
    let spring_boot = code.contains("@SpringBootApplication");
    let has_main = match ext {
        "kt" => code.lines().any(|l| {
            let t = l.trim_start();
            t.starts_with("fun main(") || t.starts_with("fun main (")
        }),
        _ => {
            code.contains("static void main(")
                || code.contains("static void main (")
                || code.contains("static def main(")
        }
    };
    if !has_main && !spring_boot {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    let package = code.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("package ")?;
        Some(rest.trim_end_matches(';').trim().to_owned())
    });
    // A Kotlin top-level `fun main` compiles into `<File>Kt`; a `companion object` main with
    // `@JvmStatic` (or Spring Boot's `runApplication`) lives in the class itself.
    let class = if ext == "kt" && !code.contains("@JvmStatic") {
        format!("{stem}Kt")
    } else {
        stem.to_owned()
    };
    let fqcn = match package {
        Some(pkg) if !pkg.is_empty() => format!("{pkg}.{class}"),
        _ => class,
    };
    Some(MainClassCandidate { fqcn, spring_boot })
}

/// Picks the `main` class: override > single `@SpringBootApplication` > single `main`.
fn pick_main(
    candidates: &[MainClassCandidate],
    main_override: Option<&str>,
) -> Result<String, RunPlanError> {
    if let Some(main) = main_override {
        return Ok(main.to_owned());
    }
    let boot: Vec<&MainClassCandidate> = candidates.iter().filter(|c| c.spring_boot).collect();
    match boot.as_slice() {
        [one] => return Ok(one.fqcn.clone()),
        [] => {}
        many => {
            return Err(RunPlanError::AmbiguousMain(
                many.iter().map(|c| c.fqcn.clone()).collect(),
            ));
        }
    }
    match candidates {
        [] => Err(RunPlanError::NoMainClass),
        [one] => Ok(one.fqcn.clone()),
        many => Err(RunPlanError::AmbiguousMain(
            many.iter().map(|c| c.fqcn.clone()).collect(),
        )),
    }
}

fn find_main_in_modules(
    root: &Path,
    markers: &[&str],
    main_override: Option<&str>,
) -> Result<(PathBuf, String), RunPlanError> {
    let mut modules = vec![root.to_path_buf()];
    modules.extend(submodules(root, markers));
    let mut found: Vec<(PathBuf, MainClassCandidate)> = Vec::new();
    for module in &modules {
        for candidate in scan_main_classes(module) {
            found.push((module.clone(), candidate));
        }
    }
    if let Some(main) = main_override {
        let module = found
            .iter()
            .find(|(_, c)| c.fqcn == main)
            .map_or_else(|| root.to_path_buf(), |(m, _)| m.clone());
        return Ok((module, main.to_owned()));
    }
    let candidates: Vec<MainClassCandidate> = found.iter().map(|(_, c)| c.clone()).collect();
    let main = pick_main(&candidates, None)?;
    let module = found
        .iter()
        .find(|(_, c)| c.fqcn == main)
        .map_or_else(|| root.to_path_buf(), |(m, _)| m.clone());
    Ok((module, main))
}

// ------------------------------------------------------------------------------------------
// Cargo
// ------------------------------------------------------------------------------------------

/// Minimal textual view of a `Cargo.toml`.
#[derive(Debug, Default)]
struct CargoManifest {
    package_name: Option<String>,
    default_run: Option<String>,
    bins: Vec<String>,
    members: Vec<String>,
    is_workspace: bool,
}

fn parse_cargo_manifest(path: &Path) -> Option<CargoManifest> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut manifest = CargoManifest::default();
    let mut section = String::new();
    let mut in_members = false;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if in_members {
            collect_quoted(line, &mut manifest.members);
            if line.contains(']') {
                in_members = false;
            }
            continue;
        }
        if line.starts_with('[') {
            section.clear();
            section.push_str(line.trim_matches(|c| c == '[' || c == ']').trim());
            if section == "workspace" {
                manifest.is_workspace = true;
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match (section.as_str(), key) {
            ("package", "name") => manifest.package_name = unquote(value),
            ("package", "default-run") => manifest.default_run = unquote(value),
            ("bin", "name") => {
                if let Some(name) = unquote(value) {
                    manifest.bins.push(name);
                }
            }
            ("workspace", "members") => {
                collect_quoted(value, &mut manifest.members);
                in_members = value.starts_with('[') && !value.contains(']');
            }
            _ => {}
        }
    }
    Some(manifest)
}

fn unquote(value: &str) -> Option<String> {
    let v = value.trim().trim_matches('"').trim_matches('\'');
    (!v.is_empty()).then(|| v.to_owned())
}

fn collect_quoted(text: &str, out: &mut Vec<String>) {
    let mut rest = text;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        out.push(after[..end].to_owned());
        rest = &after[end + 1..];
    }
}

fn cargo_has_bin(dir: &Path, manifest: &CargoManifest) -> bool {
    manifest.default_run.is_some()
        || !manifest.bins.is_empty()
        || dir.join("src/main.rs").is_file()
        || dir.join("src/bin").is_dir()
}

fn expand_members(root: &Path, members: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for member in members {
        if let Some(prefix) = member.strip_suffix("/*") {
            let base = root.join(prefix);
            let Ok(entries) = std::fs::read_dir(&base) else {
                continue;
            };
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.join("Cargo.toml").is_file())
                .collect();
            dirs.sort();
            out.extend(dirs);
        } else {
            out.push(root.join(member));
        }
    }
    out
}

fn dart_plan(root: &Path, tool: BuildTool, kind: RunKind, program: &str) -> RunPlan {
    plan(
        tool,
        kind,
        vec![RunStep {
            program: PathBuf::from(program),
            args: vec!["run".to_owned()],
            is_build_tool: true,
        }],
        root,
        kind.label(),
    )
}

fn cargo_plan(root: &Path) -> Result<RunPlan, RunPlanError> {
    let manifest =
        parse_cargo_manifest(&root.join("Cargo.toml")).ok_or(RunPlanError::NoBuildSystem)?;
    let mut args = vec!["run".to_owned()];
    let label = if manifest.package_name.is_some() && cargo_has_bin(root, &manifest) {
        // Root package (also the default member of a workspace): `cargo run` honours `default-run`.
        manifest
            .default_run
            .clone()
            .or_else(|| manifest.package_name.clone())
            .unwrap_or_else(|| "Cargo".to_owned())
    } else if manifest.is_workspace {
        let bin_crate = expand_members(root, &manifest.members)
            .into_iter()
            .find_map(|dir| {
                let member = parse_cargo_manifest(&dir.join("Cargo.toml"))?;
                cargo_has_bin(&dir, &member)
                    .then_some(member.package_name)
                    .flatten()
            })
            .ok_or(RunPlanError::NoMainClass)?;
        args.push("-p".to_owned());
        args.push(bin_crate.clone());
        bin_crate
    } else {
        return Err(RunPlanError::NoMainClass);
    };
    Ok(plan(
        BuildTool::Cargo,
        RunKind::Cargo,
        vec![RunStep {
            program: PathBuf::from("cargo"),
            args,
            is_build_tool: true,
        }],
        root,
        &label,
    ))
}

fn node_plan(root: &Path, port_offset: Option<u16>) -> Result<RunPlan, RunPlanError> {
    let scripts = kova_core::parse_package_json_scripts(root);
    let script = ["dev", "start"]
        .into_iter()
        .find_map(|name| scripts.iter().find(|entry| entry.name == name))
        .ok_or(RunPlanError::NoMainClass)?;
    let launch =
        kova_core::build_node_script_launch(root, &script.name, Some(&script.command), port_offset);
    let mut run_plan = plan(
        BuildTool::Node,
        RunKind::Node,
        vec![RunStep {
            program: launch.command.program,
            args: launch.command.args,
            is_build_tool: true,
        }],
        root,
        &script.name,
    );
    run_plan.env = launch.env;
    Ok(run_plan)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "unit tests build fixture projects on a tempdir"
)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn args(plan: &RunPlan) -> Vec<&str> {
        plan.steps
            .last()
            .unwrap()
            .args
            .iter()
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn gradle_spring_boot_uses_boot_run_with_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "gradlew", "#!/bin/sh");
        write(
            tmp.path(),
            "build.gradle.kts",
            "plugins {\n  java\n  id(\"org.springframework.boot\") version \"3.3.0\"\n}\n",
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::SpringBoot);
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].program, tmp.path().join("gradlew"));
        assert_eq!(args(&plan), ["bootRun", "--console=plain"]);
        assert_eq!(plan.label, "Spring Boot");
        assert!(plan.display().ends_with("gradlew bootRun --console=plain"));
    }

    #[test]
    fn pubspec_selects_flutter_or_dart_run_plan() {
        let flutter = tempfile::tempdir().unwrap();
        write(
            flutter.path(),
            "pubspec.yaml",
            "name: demo\ndependencies:\n\n  flutter:\n    sdk: flutter\n",
        );
        let flutter_plan = detect_run_plan(flutter.path(), None, None).unwrap();
        assert_eq!(flutter_plan.tool, BuildTool::Flutter);
        assert_eq!(flutter_plan.kind, RunKind::Flutter);
        assert_eq!(flutter_plan.steps.len(), 1);
        assert_eq!(flutter_plan.steps[0].program, PathBuf::from("flutter"));
        assert_eq!(args(&flutter_plan), ["run"]);
        assert_eq!(flutter_plan.cwd.as_path(), flutter.path());

        let dart = tempfile::tempdir().unwrap();
        write(
            dart.path(),
            "pubspec.yaml",
            "name: package\ndependencies:\n  http: ^1.0.0\n",
        );
        let dart_plan = detect_run_plan(dart.path(), None, None).unwrap();
        assert_eq!(dart_plan.tool, BuildTool::Dart);
        assert_eq!(dart_plan.kind, RunKind::Dart);
        assert_eq!(dart_plan.steps.len(), 1);
        assert_eq!(dart_plan.steps[0].program, PathBuf::from("dart"));
        assert_eq!(args(&dart_plan), ["run"]);
        assert_eq!(dart_plan.cwd.as_path(), dart.path());
    }

    #[test]
    fn gradle_spring_boot_from_version_catalog_and_commented_marker_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "build.gradle",
            "// id 'org.springframework.boot'\nplugins { alias(libs.plugins.boot) }\n",
        );
        write(
            tmp.path(),
            "gradle/libs.versions.toml",
            "[plugins]\nboot = { id = \"org.springframework.boot\", version = \"3.3.0\" }\n",
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::SpringBoot);
        assert_eq!(plan.steps[0].program, PathBuf::from("gradle"));

        let commented = tempfile::tempdir().unwrap();
        write(
            commented.path(),
            "build.gradle",
            "// id 'org.springframework.boot'\nplugins { id 'application' }\n",
        );
        let plan = detect_run_plan(commented.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::Application);
        assert_eq!(args(&plan), ["run", "--console=plain"]);
    }

    #[test]
    fn gradle_quarkus_and_submodule_spring_boot() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "build.gradle",
            "plugins { id 'io.quarkus' version '3.9.0' }\n",
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::Quarkus);
        assert_eq!(
            args(&plan),
            [
                "quarkusDev",
                "-Dquarkus.console.enabled=false",
                "--console=plain"
            ]
        );

        let multi = tempfile::tempdir().unwrap();
        write(multi.path(), "settings.gradle", "include 'lib', 'app'\n");
        write(
            multi.path(),
            "build.gradle",
            "subprojects { apply plugin: 'java' }\n",
        );
        write(
            multi.path(),
            "lib/build.gradle",
            "plugins { id 'java-library' }\n",
        );
        write(
            multi.path(),
            "app/build.gradle",
            "plugins { id 'org.springframework.boot' version '3.3.0' }\n",
        );
        let plan = detect_run_plan(multi.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::SpringBoot);
        assert_eq!(args(&plan), [":app:bootRun", "--console=plain"]);
    }

    #[test]
    fn gradle_plain_main_compiles_then_runs_java() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "build.gradle", "plugins { id 'java' }\n");
        write(
            tmp.path(),
            "src/main/java/com/acme/Main.java",
            "package com.acme;\n\npublic class Main {\n  public static void main(String[] args) {}\n}\n",
        );
        write(
            tmp.path(),
            "src/main/java/com/acme/Util.java",
            "package com.acme;\nclass Util {}\n",
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::MainClass);
        assert_eq!(plan.label, "Main");
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].args, ["classes", "--console=plain"]);
        assert_eq!(plan.steps[1].program, PathBuf::from("java"));
        assert_eq!(plan.steps[1].args[0], "-cp");
        assert!(plan.steps[1].args[1].contains("build/classes/java/main"));
        assert_eq!(plan.steps[1].args[2], "com.acme.Main");
    }

    #[test]
    fn maven_spring_boot_quarkus_and_plain_main() {
        let spring = tempfile::tempdir().unwrap();
        write(spring.path(), "mvnw", "#!/bin/sh");
        write(
            spring.path(),
            "pom.xml",
            "<project><parent><artifactId>spring-boot-starter-parent</artifactId></parent></project>",
        );
        let plan = detect_run_plan(spring.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::SpringBoot);
        assert_eq!(plan.steps[0].program, spring.path().join("mvnw"));
        assert_eq!(args(&plan), ["spring-boot:run", "-B"]);

        let quarkus = tempfile::tempdir().unwrap();
        write(
            quarkus.path(),
            "pom.xml",
            "<project><build><plugins><plugin><artifactId>quarkus-maven-plugin</artifactId></plugin></plugins></build></project>",
        );
        let plan = detect_run_plan(quarkus.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::Quarkus);
        assert_eq!(plan.steps[0].program, PathBuf::from("mvn"));
        assert_eq!(
            args(&plan),
            ["quarkus:dev", "-Dquarkus.console.enabled=false", "-B"]
        );

        let bare = tempfile::tempdir().unwrap();
        write(bare.path(), "pom.xml", "<project/>");
        write(
            bare.path(),
            "src/main/kotlin/demo/App.kt",
            "package demo\n\nfun main() {\n  println(\"hi\")\n}\n",
        );
        let plan = detect_run_plan(bare.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::MainClass);
        assert_eq!(
            args(&plan),
            ["compile", "exec:java", "-Dexec.mainClass=demo.AppKt", "-B"]
        );
    }

    #[test]
    fn maven_multi_module_spring_boot_targets_module() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "pom.xml",
            "<project><parent><artifactId>spring-boot-starter-parent</artifactId></parent><modules><module>api</module></modules></project>",
        );
        write(
            tmp.path(),
            "api/pom.xml",
            "<project><build><plugins><plugin><artifactId>spring-boot-maven-plugin</artifactId></plugin></plugins></build></project>",
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(args(&plan), ["-pl", "api", "-am", "spring-boot:run", "-B"]);
    }

    #[test]
    fn spring_boot_application_wins_and_ambiguity_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "pom.xml", "<project/>");
        write(
            tmp.path(),
            "src/main/java/a/Tool.java",
            "package a;\nclass Tool { public static void main(String[] a) {} }\n",
        );
        write(
            tmp.path(),
            "src/main/java/a/App.java",
            "package a;\n@SpringBootApplication\nclass App { public static void main(String[] a) {} }\n",
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(args(&plan)[2], "-Dexec.mainClass=a.App");

        let ambiguous = tempfile::tempdir().unwrap();
        write(ambiguous.path(), "build.gradle", "");
        write(
            ambiguous.path(),
            "src/main/java/a/One.java",
            "package a;\nclass One { public static void main(String[] a) {} }\n",
        );
        write(
            ambiguous.path(),
            "src/main/groovy/b/Two.groovy",
            "package b\nclass Two { static void main(String[] a) {} }\n",
        );
        assert_eq!(
            detect_run_plan(ambiguous.path(), None, None),
            Err(RunPlanError::AmbiguousMain(vec![
                "a.One".to_owned(),
                "b.Two".to_owned()
            ]))
        );
        let chosen = detect_run_plan(ambiguous.path(), None, Some("b.Two")).unwrap();
        assert_eq!(chosen.steps[1].args[2], "b.Two");

        let empty = tempfile::tempdir().unwrap();
        write(empty.path(), "pom.xml", "<project/>");
        assert_eq!(
            detect_run_plan(empty.path(), None, None),
            Err(RunPlanError::NoMainClass)
        );
        assert_eq!(
            detect_run_plan(tempfile::tempdir().unwrap().path(), None, None),
            Err(RunPlanError::NoBuildSystem)
        );
    }

    #[test]
    fn mixed_prefers_gradle_unless_overridden() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "build.gradle",
            "plugins { id 'org.springframework.boot' }\n",
        );
        write(
            tmp.path(),
            "pom.xml",
            "<project><artifactId>spring-boot-maven-plugin</artifactId></project>",
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(plan.tool, BuildTool::Gradle);
        assert_eq!(plan.notes, ["Detected Gradle+Maven, using Gradle"]);
        let maven = detect_run_plan(tmp.path(), Some(BuildTool::Maven), None).unwrap();
        assert_eq!(maven.tool, BuildTool::Maven);
        assert_eq!(maven.notes, Vec::<String>::new());
    }

    #[test]
    fn cargo_single_default_run_and_workspace() {
        let single = tempfile::tempdir().unwrap();
        write(single.path(), "Cargo.toml", "[package]\nname = \"demo\"\n");
        write(single.path(), "src/main.rs", "fn main() {}\n");
        let plan = detect_run_plan(single.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::Cargo);
        assert_eq!(plan.steps[0].program, PathBuf::from("cargo"));
        assert_eq!(args(&plan), ["run"]);
        assert_eq!(plan.label, "demo");

        let default_run = tempfile::tempdir().unwrap();
        write(
            default_run.path(),
            "Cargo.toml",
            "[package]\nname = \"demo\"\ndefault-run = \"server\"\n\n[[bin]]\nname = \"server\"\n",
        );
        let plan = detect_run_plan(default_run.path(), None, None).unwrap();
        assert_eq!(args(&plan), ["run"]);
        assert_eq!(plan.label, "server");

        let ws = tempfile::tempdir().unwrap();
        write(
            ws.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\n  \"crates/*\",\n]\n",
        );
        write(
            ws.path(),
            "crates/core/Cargo.toml",
            "[package]\nname = \"core\"\n",
        );
        write(ws.path(), "crates/core/src/lib.rs", "");
        write(
            ws.path(),
            "crates/zcli/Cargo.toml",
            "[package]\nname = \"zcli\"\n",
        );
        write(ws.path(), "crates/zcli/src/main.rs", "fn main() {}\n");
        let plan = detect_run_plan(ws.path(), None, None).unwrap();
        assert_eq!(args(&plan), ["run", "-p", "zcli"]);

        let lib_only = tempfile::tempdir().unwrap();
        write(lib_only.path(), "Cargo.toml", "[package]\nname = \"lib\"\n");
        write(lib_only.path(), "src/lib.rs", "");
        assert_eq!(
            detect_run_plan(lib_only.path(), None, None),
            Err(RunPlanError::NoMainClass)
        );
    }

    #[test]
    fn node_run_uses_dev_then_start_and_lockfile_manager() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "package.json",
            r#"{"scripts":{"start":"vite"}}"#,
        );
        write(tmp.path(), "yarn.lock", "");
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(plan.tool, BuildTool::Node);
        assert_eq!(plan.kind, RunKind::Node);
        assert_eq!(plan.steps[0].program, PathBuf::from("yarn"));
        assert_eq!(args(&plan), ["run", "start"]);

        write(
            tmp.path(),
            "package.json",
            r#"{"scripts":{"dev":"vite","start":"vite"}}"#,
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(args(&plan), ["run", "dev"]);

        let linked = node_script_run_plan(tmp.path(), "dev", Some(1)).unwrap();
        assert_eq!(linked.steps[0].program, PathBuf::from("yarn"));
        assert_eq!(args(&linked), ["run", "dev", "--port", "5174"]);
        assert_eq!(linked.env.get("PORT").map(String::as_str), Some("5174"));

        let next = tempfile::tempdir().unwrap();
        write(
            next.path(),
            "package.json",
            r#"{"packageManager":"pnpm@9.0.0","scripts":{"dev":"next dev","build":"next build"}}"#,
        );
        let next_dev = node_script_run_plan(next.path(), "dev", Some(2)).unwrap();
        assert_eq!(next_dev.steps[0].program, PathBuf::from("pnpm"));
        assert_eq!(args(&next_dev), ["run", "dev", "--", "--port", "3002"]);
        assert_eq!(next_dev.env.get("PORT").map(String::as_str), Some("3002"));

        let next_build = node_script_run_plan(next.path(), "build", Some(2)).unwrap();
        assert_eq!(args(&next_build), ["run", "build"]);
        assert!(!next_build.env.contains_key("PORT"));
    }

    #[test]
    fn run_labels_are_cheap_and_follow_markers() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(detect_run_label(tmp.path(), None), "");
        write(tmp.path(), "pom.xml", "<project/>");
        assert_eq!(detect_run_label(tmp.path(), None), "Maven");
        write(
            tmp.path(),
            "pom.xml",
            "<project><artifactId>quarkus-maven-plugin</artifactId></project>",
        );
        assert_eq!(detect_run_label(tmp.path(), None), "Quarkus");
        write(tmp.path(), "Cargo.toml", "[package]\nname = \"x\"\n");
        assert_eq!(
            detect_run_label(tmp.path(), Some(BuildTool::Cargo)),
            "Cargo"
        );
    }
}
