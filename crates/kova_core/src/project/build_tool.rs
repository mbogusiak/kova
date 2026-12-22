//! Maven, Gradle, and Node.js (`package.json`) project tree parsing and task command construction.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{BuildSystemKind, NodePackageManager, read_package_json};

/// Build system represented by the `BuildTools` tool window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildToolKind {
    /// Apache Maven project.
    Maven,
    /// Gradle project.
    Gradle,
    /// Node.js / React project (`package.json`).
    Node,
}

/// A script entry parsed from a project's root `package.json` `"scripts"` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageJsonScript {
    /// Script name (for example `"dev"`, `"build"`, `"test"`).
    pub name: String,
    /// Raw shell command string declared for the script (for example `"vite"` or `"next dev"`).
    pub command: String,
}

/// Resolved command, environment variables, and optional offset port for a `package.json` script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeScriptLaunchSpec {
    /// Package manager command (`pnpm`/`yarn`/`bun`/`npm run <script> ...`).
    pub command: BuildToolCommand,
    /// Extra environment variables (for example `PORT` for dev server scripts with a worktree offset).
    pub env: BTreeMap<String, String>,
    /// Computed TCP port when a non-zero worktree port offset was applied to a dev server script.
    pub computed_port: Option<u16>,
}

const VITE_DEFAULT_PORT: u16 = 5173;
const ASTRO_DEFAULT_PORT: u16 = 4321;
const NODE_DEFAULT_PORT: u16 = 3000;

const VITE_CONFIG_FILES: [&str; 6] = [
    "vite.config.ts",
    "vite.config.js",
    "vite.config.mts",
    "vite.config.mjs",
    "vite.config.cts",
    "vite.config.cjs",
];

const NEXT_CONFIG_FILES: [&str; 6] = [
    "next.config.ts",
    "next.config.js",
    "next.config.mts",
    "next.config.mjs",
    "next.config.cts",
    "next.config.cjs",
];

/// A named node in a Maven or Gradle tool window tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildTreeNode {
    /// Visible node label.
    pub name: String,
    /// Optional version, scope, or description.
    pub detail: Option<String>,
    /// Child nodes.
    pub children: Vec<Self>,
    /// Whether activating this node runs a goal/task.
    pub runnable: bool,
}

impl BuildTreeNode {
    fn branch(name: &str, children: Vec<Self>) -> Self {
        Self {
            name: name.to_owned(),
            detail: None,
            children,
            runnable: false,
        }
    }

    fn item(name: impl Into<String>, detail: Option<String>, runnable: bool) -> Self {
        Self {
            name: name.into(),
            detail,
            children: Vec::new(),
            runnable,
        }
    }
}

/// Parsed Maven or Gradle project model displayed by the tool window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildToolProject {
    /// Build system flavor.
    pub tool: BuildToolKind,
    /// Project/module display name.
    pub name: String,
    /// Top-level project sections.
    pub sections: Vec<BuildTreeNode>,
    /// Maven profiles available for activation.
    pub profiles: Vec<String>,
}

/// Options applied to Maven goal and Gradle task invocations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildCommandOptions {
    /// Build offline without resolving remote artifacts.
    pub offline: bool,
    /// Skip test execution.
    pub skip_tests: bool,
    /// Enabled Maven profiles.
    pub profiles: Vec<String>,
    /// Download source jars for dependencies.
    pub download_sources: bool,
}

/// Executable and arguments for a Maven/Gradle goal or task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildToolCommand {
    /// Program to execute (wrapper preferred when present).
    pub program: PathBuf,
    /// Process arguments.
    pub args: Vec<String>,
    /// Project working directory.
    pub working_directory: PathBuf,
}

/// Detects the tool window kind at a project root (prefers Gradle in mixed projects).
#[must_use]
pub fn detect_build_tool(root: &Path) -> Option<BuildToolKind> {
    match BuildSystemKind::detect(root) {
        BuildSystemKind::Gradle | BuildSystemKind::Mixed => Some(BuildToolKind::Gradle),
        BuildSystemKind::Maven => Some(BuildToolKind::Maven),
        BuildSystemKind::React | BuildSystemKind::Node => Some(BuildToolKind::Node),
        BuildSystemKind::Cargo
        | BuildSystemKind::Flutter
        | BuildSystemKind::Dart
        | BuildSystemKind::Unknown => None,
    }
}

/// Resolves the effective build tool root and kind for `root`, inspecting monorepo sub-modules
/// (for example `backend/build.gradle.kts` or `backend/pom.xml`) when the repository root
/// itself does not contain a Maven or Gradle manifest.
#[must_use]
pub fn resolve_build_tool_root(root: &Path) -> Option<(PathBuf, BuildToolKind)> {
    let root_tool = detect_build_tool(root);
    if matches!(
        root_tool,
        Some(BuildToolKind::Gradle | BuildToolKind::Maven)
    ) {
        return root_tool.map(|kind| (root.to_path_buf(), kind));
    }
    let modules = super::discover_workspace_modules(root, &[]);
    if let Some(jvm_module) = modules.iter().find(|m| {
        matches!(
            m.build_system,
            BuildSystemKind::Gradle | BuildSystemKind::Maven | BuildSystemKind::Mixed
        )
    }) {
        let kind = match jvm_module.build_system {
            BuildSystemKind::Maven => BuildToolKind::Maven,
            _ => BuildToolKind::Gradle,
        };
        return Some((jvm_module.root.clone(), kind));
    }
    if let Some(kind) = root_tool {
        return Some((root.to_path_buf(), kind));
    }
    modules
        .into_iter()
        .find(|m| {
            matches!(
                m.build_system,
                BuildSystemKind::React | BuildSystemKind::Node
            )
        })
        .map(|node_module| (node_module.root, BuildToolKind::Node))
}

/// Parses Maven, Gradle, or Node.js (`package.json`) build files into the tool window tree.
#[must_use]
pub fn parse_build_tool_project(root: &Path) -> Option<BuildToolProject> {
    let tool = detect_build_tool(root)?;
    match tool {
        BuildToolKind::Maven => Some(parse_maven(root)),
        BuildToolKind::Gradle => Some(parse_gradle(root)),
        BuildToolKind::Node => Some(parse_node(root)),
    }
}

/// Parses `"scripts"` from `root/package.json` in priority order:
/// `dev`, `start`, `build`, `test`, `lint`, `typecheck`, followed by remaining scripts alphabetically.
#[must_use]
pub fn parse_package_json_scripts(root: &Path) -> Vec<PackageJsonScript> {
    let pkg_path = root.join("package.json");
    let Some(pkg) = read_package_json(&pkg_path) else {
        return Vec::new();
    };
    extract_package_json_scripts(&pkg)
}

/// Parses `"scripts"` from raw `package.json` text in priority order:
/// `dev`, `start`, `build`, `test`, `lint`, `typecheck`, followed by remaining scripts alphabetically.
#[must_use]
pub fn parse_package_json_scripts_from_str(contents: &str) -> Vec<PackageJsonScript> {
    let Ok(pkg) = serde_json::from_str::<serde_json::Value>(contents) else {
        return Vec::new();
    };
    extract_package_json_scripts(&pkg)
}

fn extract_package_json_scripts(pkg: &serde_json::Value) -> Vec<PackageJsonScript> {
    let Some(scripts_obj) = pkg.get("scripts").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut scripts: Vec<PackageJsonScript> = scripts_obj
        .iter()
        .filter_map(|(name, value)| {
            let trimmed_name = name.trim();
            let command = value.as_str()?.trim();
            if trimmed_name.is_empty() || command.is_empty() {
                return None;
            }
            Some(PackageJsonScript {
                name: trimmed_name.to_owned(),
                command: command.to_owned(),
            })
        })
        .collect();
    scripts.sort_by(|a, b| {
        package_script_priority(&a.name)
            .cmp(&package_script_priority(&b.name))
            .then_with(|| a.name.cmp(&b.name))
    });
    scripts
}

fn package_script_priority(name: &str) -> u8 {
    match name {
        "dev" => 0,
        "start" => 1,
        "build" => 2,
        "test" => 3,
        "lint" => 4,
        "typecheck" => 5,
        _ => 6,
    }
}

/// Returns `true` when `script_name` is a long-running Node/React dev or preview server script.
#[must_use]
pub fn is_dev_server_script(script_name: &str) -> bool {
    matches!(script_name, "dev" | "start" | "serve" | "preview")
}

/// Detects the default TCP port for a Node/React dev server (`5173` for Vite, `4321` for Astro,
/// `3000` for Next.js / CRA / generic Node).
#[must_use]
pub fn detect_node_dev_base_port(root: &Path, script_command: Option<&str>) -> u16 {
    if let Some(cmd) = script_command {
        if command_mentions_tool(cmd, "vite") {
            return VITE_DEFAULT_PORT;
        }
        if command_mentions_tool(cmd, "next") {
            return NODE_DEFAULT_PORT;
        }
        if command_mentions_tool(cmd, "astro") {
            return ASTRO_DEFAULT_PORT;
        }
    }
    if VITE_CONFIG_FILES
        .iter()
        .any(|file| root.join(file).is_file())
    {
        return VITE_DEFAULT_PORT;
    }
    NODE_DEFAULT_PORT
}

/// Builds a package-manager launch specification for a `package.json` script, injecting `PORT`
/// (and `--port <port>` for Vite/Next) when `port_offset` is non-zero on a dev server script.
#[must_use]
pub fn build_node_script_launch(
    root: &Path,
    script_name: &str,
    script_command: Option<&str>,
    port_offset: Option<u16>,
) -> NodeScriptLaunchSpec {
    let pm = NodePackageManager::detect(root).unwrap_or(NodePackageManager::Npm);
    let program = PathBuf::from(pm.command_name());
    let mut args = if script_name.is_empty() {
        Vec::new()
    } else {
        vec!["run".to_owned(), script_name.to_owned()]
    };
    let mut env = BTreeMap::new();
    let mut computed_port = None;

    if is_dev_server_script(script_name)
        && let Some(offset) = port_offset
        && offset > 0
    {
        let base_port = detect_node_dev_base_port(root, script_command);
        if let Some(port) = base_port.checked_add(offset) {
            computed_port = Some(port);
            let port_str = port.to_string();
            env.insert("PORT".to_owned(), port_str.clone());
            if should_pass_port_flag(root, script_command) {
                match pm {
                    NodePackageManager::Npm
                    | NodePackageManager::Pnpm
                    | NodePackageManager::Bun => {
                        args.push("--".to_owned());
                        args.push("--port".to_owned());
                        args.push(port_str);
                    }
                    NodePackageManager::Yarn => {
                        args.push("--port".to_owned());
                        args.push(port_str);
                    }
                }
            }
        }
    }

    NodeScriptLaunchSpec {
        command: BuildToolCommand {
            program,
            args,
            working_directory: root.to_path_buf(),
        },
        env,
        computed_port,
    }
}

fn should_pass_port_flag(root: &Path, script_command: Option<&str>) -> bool {
    if let Some(cmd) = script_command {
        if cmd.contains("--port") || cmd.split_whitespace().any(|tok| tok == "-p") {
            return false;
        }
        if command_mentions_tool(cmd, "vite") || command_mentions_tool(cmd, "next") {
            return true;
        }
    }
    VITE_CONFIG_FILES
        .iter()
        .any(|file| root.join(file).is_file())
        || NEXT_CONFIG_FILES
            .iter()
            .any(|file| root.join(file).is_file())
}

fn command_mentions_tool(command: &str, tool: &str) -> bool {
    command.split_whitespace().any(|token| {
        let stripped = token
            .rsplit('/')
            .next()
            .unwrap_or(token)
            .trim_matches(['"', '\'', ';', '&', '|']);
        stripped.eq_ignore_ascii_case(tool)
    })
}

fn parse_node(root: &Path) -> BuildToolProject {
    let pkg = read_package_json(&root.join("package.json"));
    let name = pkg
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "Node.js".to_owned());
    let scripts: Vec<BuildTreeNode> = pkg
        .as_ref()
        .map_or_else(Vec::new, extract_package_json_scripts)
        .into_iter()
        .map(|script| BuildTreeNode::item(script.name, Some(script.command), true))
        .collect();
    let mut dependencies = Vec::new();
    if let Some(pkg) = pkg.as_ref() {
        for section in ["dependencies", "devDependencies"] {
            if let Some(obj) = pkg.get(section).and_then(serde_json::Value::as_object) {
                for (dep, version) in obj {
                    let detail = version.as_str().map(str::to_owned);
                    dependencies.push(BuildTreeNode::item(dep, detail, false));
                }
            }
        }
    }
    let mut sections = vec![BuildTreeNode::branch("Scripts", scripts)];
    if !dependencies.is_empty() {
        sections.push(BuildTreeNode::branch("Dependencies", dependencies));
    }
    BuildToolProject {
        tool: BuildToolKind::Node,
        name,
        sections,
        profiles: Vec::new(),
    }
}

fn parse_maven(root: &Path) -> BuildToolProject {
    let pom_path = root.join("pom.xml");
    let text = std::fs::read_to_string(&pom_path).unwrap_or_default();
    let name = xml_value(&text, "artifactId")
        .or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "Maven".to_owned());
    let profiles = xml_blocks(&text, "profile")
        .into_iter()
        .filter_map(|block| xml_value(block, "id"))
        .collect::<Vec<_>>();
    let lifecycle = [
        "clean", "validate", "compile", "test", "package", "verify", "install", "site", "deploy",
    ]
    .into_iter()
    .map(|goal| BuildTreeNode::item(goal, None, true))
    .collect();
    let plugins = maven_plugins(&text);
    let dependencies = xml_blocks(&text, "dependency")
        .into_iter()
        .filter_map(|block| {
            let group = xml_value(block, "groupId")?;
            let artifact = xml_value(block, "artifactId")?;
            let version = xml_value(block, "version");
            let scope = xml_value(block, "scope");
            Some(BuildTreeNode::item(
                format!("{group}:{artifact}"),
                version.or(scope),
                false,
            ))
        })
        .collect();
    let mut repositories: Vec<BuildTreeNode> = xml_blocks(&text, "repository")
        .into_iter()
        .filter_map(|block| {
            xml_value(block, "url").map(|url| {
                BuildTreeNode::item(
                    xml_value(block, "id").unwrap_or(url.clone()),
                    Some(url),
                    false,
                )
            })
        })
        .collect();
    if repositories.is_empty() {
        repositories.push(BuildTreeNode::item(
            "central",
            Some("https://repo.maven.apache.org/maven2".to_owned()),
            false,
        ));
    }
    let modules = maven_modules(root, &text);
    let mut sections = vec![
        BuildTreeNode::branch(
            "Profiles",
            profiles
                .clone()
                .into_iter()
                .map(|p| BuildTreeNode::item(p, None, false))
                .collect(),
        ),
        BuildTreeNode::branch("Lifecycle", lifecycle),
        BuildTreeNode::branch("Plugins", plugins),
        BuildTreeNode::branch("Dependencies", dependencies),
        BuildTreeNode::branch("Repositories", repositories),
    ];
    if !modules.is_empty() {
        sections.insert(0, BuildTreeNode::branch("Modules", modules));
    }
    BuildToolProject {
        tool: BuildToolKind::Maven,
        name,
        profiles,
        sections,
    }
}

fn maven_modules(root: &Path, text: &str) -> Vec<BuildTreeNode> {
    xml_blocks(text, "module")
        .into_iter()
        .filter_map(strip_tags)
        .filter_map(|module| {
            let module_root = root.join(&module);
            let module_pom = module_root.join("pom.xml");
            let module_text = std::fs::read_to_string(module_pom).ok()?;
            let module_name =
                xml_value(&module_text, "artifactId").unwrap_or_else(|| module.clone());
            Some(
                BuildTreeNode::branch(&module_name, parse_maven(&module_root).sections)
                    .with_detail(Some(module)),
            )
        })
        .collect::<Vec<_>>()
}

fn maven_plugins(text: &str) -> Vec<BuildTreeNode> {
    let mut seen_plugins = std::collections::BTreeSet::new();
    xml_blocks(text, "plugin")
        .into_iter()
        .filter_map(|block| {
            let artifact = xml_value(block, "artifactId")?;
            if !seen_plugins.insert(artifact.clone()) {
                return None;
            }
            let group = xml_value(block, "groupId")
                .unwrap_or_else(|| "org.apache.maven.plugins".to_owned());
            let version = xml_value(block, "version");
            let prefix = maven_plugin_prefix(&artifact);
            let mut goals: Vec<String> = xml_blocks(block, "goal")
                .into_iter()
                .filter_map(|g| strip_tags(g).map(|goal| format!("{prefix}:{goal}")))
                .collect();
            for default_goal in default_maven_plugin_goals(&prefix) {
                let qualified = format!("{prefix}:{default_goal}");
                if !goals.contains(&qualified) {
                    goals.push(qualified);
                }
            }
            let goal_nodes = goals
                .into_iter()
                .map(|goal| BuildTreeNode::item(goal, None, true))
                .collect();
            let plugin_label = if prefix == artifact {
                artifact
            } else {
                format!("{prefix} ({artifact})")
            };
            Some(
                BuildTreeNode::branch(&plugin_label, goal_nodes)
                    .with_detail(version.or(Some(group))),
            )
        })
        .collect()
}

fn default_maven_plugin_goals(prefix: &str) -> &'static [&'static str] {
    match prefix {
        "spring-boot" => &["run", "repackage", "build-image", "start", "stop"],
        "compiler" => &["compile", "testCompile"],
        "surefire" => &["test"],
        "failsafe" => &["integration-test", "verify"],
        "clean" => &["clean"],
        "jar" => &["jar", "test-jar"],
        "war" => &["war", "exploded"],
        "install" => &["install"],
        "deploy" => &["deploy"],
        "resources" => &["resources", "testResources"],
        "dependency" => &["tree", "analyze", "resolve", "sources"],
        "site" => &["site", "run"],
        "flyway" => &["migrate", "info", "validate", "clean", "repair"],
        "liquibase" => &["update", "status", "diff", "rollback"],
        "spotless" => &["check", "apply"],
        "checkstyle" => &["check", "checkstyle"],
        "jacoco" => &["report", "check", "prepare-agent"],
        "shade" => &["shade"],
        _ => &[],
    }
}

fn maven_plugin_prefix(artifact: &str) -> String {
    artifact
        .strip_prefix("maven-")
        .and_then(|name| name.strip_suffix("-plugin"))
        .or_else(|| artifact.strip_suffix("-maven-plugin"))
        .or_else(|| artifact.strip_suffix("-plugin"))
        .unwrap_or(artifact)
        .to_owned()
}

trait NodeDetail {
    fn with_detail(self, detail: Option<String>) -> Self;
}
impl NodeDetail for BuildTreeNode {
    fn with_detail(mut self, detail: Option<String>) -> Self {
        self.detail = detail;
        self
    }
}

fn parse_gradle(root: &Path) -> BuildToolProject {
    let file = ["build.gradle.kts", "build.gradle"]
        .into_iter()
        .map(|f| root.join(f))
        .find(|p| p.is_file());
    let text = file
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let settings = ["settings.gradle.kts", "settings.gradle"]
        .into_iter()
        .map(|f| root.join(f))
        .find(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let name = gradle_root_project_name(&settings).unwrap_or_else(|| {
        root.file_name()
            .map_or_else(|| "Gradle".to_owned(), |n| n.to_string_lossy().into_owned())
    });
    let task_groups = gradle_task_groups(&text);
    let dependencies = gradle_dependencies(&text);
    let repositories = gradle_repositories(&text);
    let plugins = gradle_plugins(&text);
    let modules = gradle_modules(root, &settings, &text);
    let mut sections = vec![
        BuildTreeNode::branch("Tasks", task_groups),
        BuildTreeNode::branch("Plugins", plugins),
        BuildTreeNode::branch("Dependencies", dependencies),
        BuildTreeNode::branch("Repositories", repositories),
    ];
    if !modules.is_empty() {
        sections.insert(0, BuildTreeNode::branch("Modules", modules));
    }
    BuildToolProject {
        tool: BuildToolKind::Gradle,
        name,
        profiles: Vec::new(),
        sections,
    }
}

fn gradle_root_project_name(settings: &str) -> Option<String> {
    for line in settings.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("rootProject.name") {
            let value = rest
                .trim_start()
                .strip_prefix('=')?
                .trim()
                .trim_matches(['"', '\'']);
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// Parses the plain-text output of `./gradlew tasks --all --console=plain` into grouped
/// [`BuildTreeNode`] branches (`application`, `build`, `verification`, `publishing`, `help`,
/// `other`) preserving task descriptions in [`BuildTreeNode::detail`] (`KOVA-151`).
#[must_use]
pub fn parse_gradle_tasks_output(stdout: &str) -> Vec<BuildTreeNode> {
    let mut groups: Vec<(String, Vec<BuildTreeNode>)> = Vec::new();
    let mut current_group: Option<String> = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.chars().all(|c| c == '-') {
            continue;
        }
        if let Some(header) = line.strip_suffix(" tasks")
            && !header.contains(" - ")
            && !header.starts_with('>')
        {
            current_group = Some(header.trim().to_ascii_lowercase());
            continue;
        }
        if line.starts_with("Rules") || line.starts_with("To see ") || line.starts_with("BUILD ") {
            current_group = None;
            continue;
        }
        let Some(group_name) = current_group.as_deref() else {
            continue;
        };
        let (task_name, detail) = match line.split_once(" - ") {
            Some((name, desc)) => (name.trim(), Some(desc.trim().to_owned())),
            None => (line, None),
        };
        if task_name.is_empty() || task_name.contains(' ') {
            continue;
        }
        if let Some((_, bucket)) = groups.iter_mut().find(|(g, _)| g == group_name) {
            if !bucket.iter().any(|existing| existing.name == task_name) {
                bucket.push(BuildTreeNode::item(task_name, detail, true));
            }
        } else {
            groups.push((
                group_name.to_owned(),
                vec![BuildTreeNode::item(task_name, detail, true)],
            ));
        }
    }

    groups
        .into_iter()
        .filter(|(_, items)| !items.is_empty())
        .map(|(name, items)| BuildTreeNode::branch(&name, items))
        .collect()
}

/// Merges live-discovered Gradle task groups (from [`parse_gradle_tasks_output`]) into an
/// existing [`BuildToolProject`]'s `Tasks` section without duplicating task names (`KOVA-151`).
pub fn merge_gradle_live_tasks(project: &mut BuildToolProject, discovered: Vec<BuildTreeNode>) {
    if discovered.is_empty() || project.tool != BuildToolKind::Gradle {
        return;
    }
    let Some(tasks_section) = project.sections.iter_mut().find(|s| s.name == "Tasks") else {
        project
            .sections
            .insert(0, BuildTreeNode::branch("Tasks", discovered));
        return;
    };
    for group in discovered {
        if let Some(existing_group) = tasks_section
            .children
            .iter_mut()
            .find(|g| g.name.eq_ignore_ascii_case(&group.name))
        {
            for task in group.children {
                if let Some(existing) = existing_group
                    .children
                    .iter_mut()
                    .find(|t| t.name == task.name)
                {
                    if existing.detail.is_none() {
                        existing.detail = task.detail;
                    }
                } else {
                    existing_group.children.push(task);
                }
            }
        } else {
            tasks_section.children.push(group);
        }
    }
}

fn gradle_task_groups(text: &str) -> Vec<BuildTreeNode> {
    let has_spring_boot = text.contains("org.springframework.boot") || text.contains("bootRun");
    let mut build_tasks = vec![
        BuildTreeNode::item("assemble", None, true),
        BuildTreeNode::item("build", None, true),
        BuildTreeNode::item("clean", None, true),
        BuildTreeNode::item("classes", None, true),
        BuildTreeNode::item("jar", None, true),
    ];
    if has_spring_boot {
        build_tasks.push(BuildTreeNode::item("bootJar", None, true));
    }
    let verification_tasks = vec![
        BuildTreeNode::item("check", None, true),
        BuildTreeNode::item("test", None, true),
    ];
    let mut application_tasks = Vec::new();
    if has_spring_boot {
        application_tasks.push(BuildTreeNode::item("bootRun", None, true));
    }
    if text.contains("application") || !has_spring_boot {
        application_tasks.push(BuildTreeNode::item("run", None, true));
    }
    let help_tasks = vec![
        BuildTreeNode::item("dependencies", None, true),
        BuildTreeNode::item("projects", None, true),
        BuildTreeNode::item("tasks", None, true),
    ];
    let known_names: [&str; 12] = [
        "assemble",
        "build",
        "clean",
        "classes",
        "jar",
        "bootJar",
        "check",
        "test",
        "bootRun",
        "run",
        "dependencies",
        "tasks",
    ];
    let mut other_tasks = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(task) = trimmed
            .strip_prefix("tasks.register(")
            .or_else(|| trimmed.strip_prefix("tasks.named("))
            .or_else(|| trimmed.strip_prefix("task "))
        {
            let name = task
                .trim_start_matches(['\'', '"'])
                .split(['\'', '"', '(', ' ', ':'])
                .next()
                .unwrap_or_default();
            if !name.is_empty()
                && !known_names.contains(&name)
                && !other_tasks.iter().any(|t: &BuildTreeNode| t.name == name)
            {
                other_tasks.push(BuildTreeNode::item(name, None, true));
            }
        }
    }
    let mut task_groups = vec![
        BuildTreeNode::branch("build", build_tasks),
        BuildTreeNode::branch("verification", verification_tasks),
        BuildTreeNode::branch("application", application_tasks),
        BuildTreeNode::branch("help", help_tasks),
    ];
    if !other_tasks.is_empty() {
        task_groups.push(BuildTreeNode::branch("other", other_tasks));
    }
    task_groups
}

fn gradle_modules(root: &Path, settings: &str, build_file: &str) -> Vec<BuildTreeNode> {
    let mut included = extract_gradle_includes(settings);
    if build_file.contains("include(") {
        included.extend(extract_gradle_includes(build_file));
    }
    let mut unique = Vec::new();
    for module in included {
        if !module.is_empty() && !unique.contains(&module) {
            unique.push(module);
        }
    }
    unique
        .into_iter()
        .filter_map(|module| {
            let module_root = root.join(&module);
            let has_build = ["build.gradle.kts", "build.gradle"]
                .into_iter()
                .any(|file| module_root.join(file).is_file());
            has_build.then(|| {
                let module_project = parse_gradle(&module_root);
                BuildTreeNode::branch(&module_project.name, module_project.sections)
                    .with_detail(Some(module))
            })
        })
        .collect()
}

/// Extracts subproject paths from both single-line and multi-line `include(...)` / `include '...'`
/// statements in `settings.gradle(.kts)` (`KOVA-151`).
fn extract_gradle_includes(text: &str) -> Vec<String> {
    let mut modules = Vec::new();
    let mut in_multiline_include = false;

    for raw_line in text.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let body = if in_multiline_include {
            if let Some((before_close, _)) = line.split_once(')') {
                in_multiline_include = false;
                before_close
            } else {
                line
            }
        } else if let Some(rest) = line.strip_prefix("include") {
            let rest = rest.trim_start();
            if let Some(after_paren) = rest.strip_prefix('(') {
                if let Some((inside, _)) = after_paren.split_once(')') {
                    inside
                } else {
                    in_multiline_include = true;
                    after_paren
                }
            } else if rest.starts_with(['\'', '"']) {
                rest
            } else {
                continue;
            }
        } else {
            continue;
        };

        for entry in body.split(',') {
            let cleaned = entry
                .trim_matches([' ', '\t', '\'', '"', ')'])
                .trim_start_matches(':')
                .replace(':', "/");
            if !cleaned.is_empty() {
                modules.push(cleaned);
            }
        }
    }
    modules
}

fn gradle_dependencies(text: &str) -> Vec<BuildTreeNode> {
    let mut grouped: Vec<(&'static str, Vec<BuildTreeNode>)> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        let (configuration, rest) = if let Some((configuration, rest)) = line.split_once('(') {
            (configuration.trim(), rest.trim_end_matches([')', ' ']))
        } else if let Some((configuration, rest)) = line.split_once(char::is_whitespace) {
            (configuration.trim(), rest.trim())
        } else {
            continue;
        };
        let classpath_group = match configuration {
            "implementation" | "api" | "compileOnly" => "compileClasspath",
            "runtimeOnly" | "developmentOnly" => "runtimeClasspath",
            "testImplementation" | "testCompileOnly" => "testCompileClasspath",
            "testRuntimeOnly" => "testRuntimeClasspath",
            "annotationProcessor" | "kapt" | "ksp" => "annotationProcessor",
            _ => continue,
        };
        let unwrapped = rest
            .strip_prefix("platform(")
            .or_else(|| rest.strip_prefix("enforcedPlatform("))
            .map_or(rest, |inner| inner.trim_end_matches([')', ' ']));
        let coordinate = unwrapped.trim_matches([')', '\'', '"', ' ']);
        if coordinate.is_empty() {
            continue;
        }
        let item = BuildTreeNode::item(coordinate, Some(configuration.to_owned()), false);
        if let Some((_, list)) = grouped.iter_mut().find(|(g, _)| *g == classpath_group) {
            list.push(item);
        } else {
            grouped.push((classpath_group, vec![item]));
        }
    }

    if grouped.len() <= 1 {
        return grouped
            .into_iter()
            .next()
            .map_or_else(Vec::new, |(_, items)| items);
    }

    grouped
        .into_iter()
        .map(|(group, items)| BuildTreeNode::branch(group, items))
        .collect()
}

fn gradle_repositories(text: &str) -> Vec<BuildTreeNode> {
    let mut repos = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        let candidate = if [
            "mavenCentral()",
            "google()",
            "mavenLocal()",
            "gradlePluginPortal()",
        ]
        .contains(&line)
        {
            Some(line.trim_end_matches("()").to_owned())
        } else if let Some(rest) = line.strip_prefix("maven(") {
            let url = rest
                .split_once(')')
                .map_or(rest, |(u, _)| u)
                .trim_matches(['"', '\'', ' ']);
            (!url.is_empty()).then(|| url.to_owned())
        } else if let Some(idx) = line.find("url") {
            let rest = &line[idx + 3..];
            let trimmed = rest
                .trim_start()
                .trim_start_matches('=')
                .trim()
                .trim_end_matches(['}', ' ']);
            let unwrapped = trimmed
                .strip_prefix("uri(")
                .map_or(trimmed, |inner| inner.trim_end_matches([')', ' ']));
            let url = unwrapped.trim_matches(['\'', '"', ' ']);
            (!url.is_empty()).then(|| url.to_owned())
        } else {
            None
        };
        if let Some(name) = candidate
            && !repos.iter().any(|r: &BuildTreeNode| r.name == name)
        {
            repos.push(BuildTreeNode::item(name, None, false));
        }
    }
    repos
}

fn gradle_plugins(text: &str) -> Vec<BuildTreeNode> {
    let mut in_plugins = false;
    let mut plugins = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        if line.starts_with("plugins {") {
            in_plugins = true;
            continue;
        }
        if in_plugins && line.starts_with('}') {
            in_plugins = false;
            continue;
        }
        if !in_plugins || line.is_empty() {
            continue;
        }
        let id = if let Some(rest) = line
            .strip_prefix("id(")
            .or_else(|| line.strip_prefix("id "))
        {
            rest.split_once(')')
                .map_or(rest, |(value, _)| value)
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_matches(['\'', '"', ' ', '('])
                .to_owned()
        } else if let Some(rest) = line.strip_prefix("kotlin(") {
            let plugin = rest
                .split_once(')')
                .map_or(rest, |(value, _)| value)
                .trim_matches(['\'', '"', ' ']);
            if plugin.is_empty() {
                String::new()
            } else {
                format!("org.jetbrains.kotlin.{plugin}")
            }
        } else if let Some(rest) = line.strip_prefix("alias(") {
            rest.split_once(')')
                .map_or(rest, |(value, _)| value)
                .trim()
                .to_owned()
        } else if matches!(line, "java" | "application" | "groovy" | "jacoco" | "war") {
            line.to_owned()
        } else {
            String::new()
        };
        if !id.is_empty() && !plugins.iter().any(|p: &BuildTreeNode| p.name == id) {
            plugins.push(BuildTreeNode::item(id, None, false));
        }
    }
    plugins
}

fn xml_blocks<'a>(text: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut rest = text;
    let mut blocks = Vec::new();
    while let Some(start) = rest.find(&open) {
        let boundary = rest[start + open.len()..].chars().next();
        match boundary {
            Some('>') => {}
            Some(c) if c.is_ascii_whitespace() => {}
            _ => {
                rest = &rest[start + open.len()..];
                continue;
            }
        }
        let after_open = match rest[start..].find('>') {
            Some(end) => start + end + 1,
            None => break,
        };
        let Some(end) = rest[after_open..].find(&close).map(|n| after_open + n) else {
            break;
        };
        blocks.push(&rest[after_open..end]);
        rest = &rest[end + close.len()..];
    }
    blocks
}
fn xml_value(text: &str, tag: &str) -> Option<String> {
    xml_blocks(text, tag).first().and_then(|v| strip_tags(v))
}
fn strip_tags(value: &str) -> Option<String> {
    let value = value.trim();
    let end = value.find('<').unwrap_or(value.len());
    let value = value[..end].trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Builds a safe wrapper command for a selected Maven goal, Gradle task, or Node.js script.
#[must_use]
pub fn build_tool_command(
    root: &Path,
    tool: BuildToolKind,
    target: &str,
    options: &BuildCommandOptions,
) -> BuildToolCommand {
    if tool == BuildToolKind::Node {
        return build_node_script_launch(root, target, None, None).command;
    }
    let (module, target) = split_module_target(target);
    let (program, mut args) = match tool {
        BuildToolKind::Maven => (
            if root.join("mvnw").is_file() {
                root.join("mvnw")
            } else {
                PathBuf::from("mvn")
            },
            Vec::new(),
        ),
        BuildToolKind::Gradle => (
            if root.join("gradlew").is_file() {
                root.join("gradlew")
            } else {
                PathBuf::from("gradle")
            },
            Vec::new(),
        ),
        BuildToolKind::Node => unreachable!("handled above"),
    };
    if let Some(module) = module {
        if tool == BuildToolKind::Maven {
            args.extend(["-pl".to_owned(), module.to_owned()]);
            if !target.is_empty() {
                args.push(target.to_owned());
            }
        } else if !target.is_empty() {
            let gradle_module = module.replace('/', ":");
            args.push(format!(":{gradle_module}:{target}"));
        }
    } else if !target.is_empty() {
        args.push(target.to_owned());
    }
    if options.offline {
        args.push(if tool == BuildToolKind::Maven {
            "-o".to_owned()
        } else {
            "--offline".to_owned()
        });
    }
    if options.skip_tests {
        args.push(if tool == BuildToolKind::Maven {
            "-DskipTests".to_owned()
        } else {
            "-x".to_owned()
        });
        if tool == BuildToolKind::Gradle {
            args.push("test".to_owned());
        }
    }
    if tool == BuildToolKind::Maven && !options.profiles.is_empty() {
        args.push(format!("-P{}", options.profiles.join(",")));
    }
    if options.download_sources && tool == BuildToolKind::Maven && target != "dependency:sources" {
        args.push("dependency:sources".to_owned());
    }
    BuildToolCommand {
        program,
        args,
        working_directory: root.to_path_buf(),
    }
}

/// Builds a Gradle test invocation (`./gradlew test --tests ...`) supporting both root and
/// subproject targets (`module:backend::com.acme.OrderTest#creates`) (`KOVA-153`).
#[must_use]
pub fn gradle_test_command(
    root: &Path,
    target: Option<&str>,
    options: &BuildCommandOptions,
) -> BuildToolCommand {
    let mut cmd = build_tool_command(
        root,
        BuildToolKind::Gradle,
        "test",
        &BuildCommandOptions {
            skip_tests: false,
            ..options.clone()
        },
    );
    if let Some(raw_target) = target.map(str::trim).filter(|t| !t.is_empty()) {
        let (module, spec) = raw_target
            .strip_prefix("module:")
            .and_then(|rest| rest.split_once("::"))
            .map_or((None, raw_target), |(m, s)| (Some(m), s));
        if let Some(module) = module {
            let gradle_module = module.replace('/', ":");
            if let Some(first) = cmd.args.first_mut() {
                *first = format!(":{gradle_module}:test");
            }
        }
        let normalized = spec.replace('#', ".");
        cmd.args.push("--tests".to_owned());
        cmd.args.push(normalized);
    }
    cmd
}

/// Builds a Gradle debug invocation (`--debug-jvm` for JDWP/DAP attach) (`KOVA-153`).
#[must_use]
pub fn gradle_debug_command(
    root: &Path,
    task: &str,
    options: &BuildCommandOptions,
) -> BuildToolCommand {
    let mut cmd = build_tool_command(root, BuildToolKind::Gradle, task, options);
    if !cmd.args.iter().any(|arg| arg == "--debug-jvm") {
        cmd.args.push("--debug-jvm".to_owned());
    }
    cmd
}

fn split_module_target(target: &str) -> (Option<&str>, &str) {
    target
        .strip_prefix("module:")
        .and_then(|target| target.split_once("::"))
        .map_or((None, target), |(module, goal)| (Some(module), goal))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_maven_sections_profiles_plugins_dependencies_and_repositories() {
        let root = std::env::temp_dir().join(format!("kova-maven-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create temp project");
        std::fs::write(root.join("pom.xml"), r"<project><artifactId>demo</artifactId><modules><module>module-a</module></modules><profiles><profile><id>dev</id></profile><profile><id>prod</id></profile></profiles><build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><version>3.13</version><executions><execution><goals><goal>compile</goal></goals></execution></executions></plugin></plugins></build><dependencies><dependency><groupId>org.example</groupId><artifactId>lib</artifactId><version>1.2</version><scope>test</scope></dependency></dependencies><repositories><repository><id>central-mirror</id><url>https://repo.example</url></repository></repositories></project>").expect("write pom");
        std::fs::create_dir_all(root.join("module-a")).expect("create module directory");
        std::fs::write(
            root.join("module-a/pom.xml"),
            "<project><artifactId>module-a</artifactId></project>",
        )
        .expect("write module pom");
        let project = parse_build_tool_project(&root).expect("Maven project");
        assert_eq!(project.tool, BuildToolKind::Maven);
        assert_eq!(project.name, "demo");
        assert_eq!(project.profiles, ["dev", "prod"]);
        assert!(project.sections.iter().any(|section| {
            section.name == "Profiles"
                && section
                    .children
                    .iter()
                    .map(|node| node.name.as_str())
                    .collect::<Vec<_>>()
                    == ["dev", "prod"]
        }));
        assert!(
            project
                .sections
                .iter()
                .any(|s| s.name == "Lifecycle" && s.children.iter().any(|n| n.name == "verify"))
        );
        assert!(project.sections.iter().any(|s| {
            s.name == "Plugins"
                && s.children.iter().any(|plugin| {
                    plugin.name.contains("maven-compiler-plugin")
                        && plugin
                            .children
                            .iter()
                            .any(|goal| goal.name == "compiler:compile")
                })
        }));
        assert!(project.sections.iter().any(|section| {
            section.name == "Modules"
                && section
                    .children
                    .iter()
                    .any(|module| module.name == "module-a")
        }));
        assert!(project.sections.iter().any(|s| {
            s.name == "Dependencies"
                && s.children
                    .iter()
                    .any(|n| n.detail.as_deref() == Some("1.2"))
        }));
        assert!(
            project.sections.iter().any(|s| s.name == "Repositories"
                && s.children.iter().any(|n| n.name == "central-mirror"))
        );
        std::fs::remove_dir_all(root).expect("remove temp project");
    }

    #[test]
    fn parses_gradle_tasks_plugins_dependencies_and_repositories() {
        let root = std::env::temp_dir().join(format!("kova-gradle-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create temp project");
        std::fs::write(root.join("build.gradle"), "plugins {\n id 'org.springframework.boot' version '3.3'\n}\nrepositories {\n mavenCentral()\n}\ndependencies {\n implementation 'org.example:lib:1.0'\n}\ntasks.register('hello') { }\n").expect("write gradle");
        std::fs::write(root.join("settings.gradle"), "include ':app'\n")
            .expect("write Gradle settings");
        std::fs::create_dir_all(root.join("app")).expect("create Gradle module");
        std::fs::write(root.join("app/build.gradle"), "").expect("write Gradle module build");
        let project = parse_build_tool_project(&root).expect("Gradle project");
        assert_eq!(project.tool, BuildToolKind::Gradle);
        assert!(project.sections.iter().any(|s| {
            s.name == "Tasks"
                && s.children
                    .iter()
                    .any(|group| group.children.iter().any(|n| n.name == "hello"))
        }));
        assert!(project.sections.iter().any(|s| {
            s.name == "Plugins"
                && s.children
                    .iter()
                    .any(|n| n.name == "org.springframework.boot")
        }));
        assert!(project.sections.iter().any(|s| {
            s.name == "Dependencies"
                && s.children
                    .iter()
                    .any(|n| n.name.contains("org.example:lib:1.0"))
        }));
        assert!(project.sections.iter().any(
            |s| s.name == "Repositories" && s.children.iter().any(|n| n.name == "mavenCentral")
        ));
        assert!(project.sections.iter().any(|section| {
            section.name == "Modules" && section.children.iter().any(|module| module.name == "app")
        }));

        std::fs::write(
            root.join("build.gradle.kts"),
            "plugins {\n id(\"org.example.kotlin\") version \"1.0\"\n}\ndependencies {\n implementation(\"org.example:kotlin-lib:2.0\")\n}\n",
        )
        .expect("write Kotlin Gradle build");
        let kotlin_project = parse_build_tool_project(&root).expect("Kotlin Gradle project");
        assert!(kotlin_project.sections.iter().any(|section| {
            section.name == "Plugins"
                && section
                    .children
                    .iter()
                    .any(|node| node.name == "org.example.kotlin")
        }));
        assert!(kotlin_project.sections.iter().any(|section| {
            section.name == "Dependencies"
                && section
                    .children
                    .iter()
                    .any(|node| node.name == "org.example:kotlin-lib:2.0")
        }));
        std::fs::remove_dir_all(root).expect("remove temp project");
    }

    #[test]
    fn command_builder_applies_profiles_offline_skip_tests_and_download_sources() {
        let root = Path::new("/workspace/demo");
        let options = BuildCommandOptions {
            offline: true,
            skip_tests: true,
            profiles: vec!["dev".to_owned(), "local".to_owned()],
            download_sources: true,
        };
        let maven = build_tool_command(root, BuildToolKind::Maven, "verify", &options);
        assert_eq!(maven.program, Path::new("mvn"));
        assert_eq!(
            maven.args,
            [
                "verify",
                "-o",
                "-DskipTests",
                "-Pdev,local",
                "dependency:sources"
            ]
        );
        let maven_sources =
            build_tool_command(root, BuildToolKind::Maven, "dependency:sources", &options);
        assert_eq!(
            maven_sources
                .args
                .iter()
                .filter(|arg| *arg == "dependency:sources")
                .count(),
            1,
        );
        let maven_module = build_tool_command(
            root,
            BuildToolKind::Maven,
            "module:module-a::compiler:compile",
            &options,
        );
        assert_eq!(
            maven_module.args,
            [
                "-pl",
                "module-a",
                "compiler:compile",
                "-o",
                "-DskipTests",
                "-Pdev,local",
                "dependency:sources"
            ]
        );
        let gradle = build_tool_command(root, BuildToolKind::Gradle, "build", &options);
        assert_eq!(gradle.args, ["build", "--offline", "-x", "test"]);
        assert!(!gradle.args.iter().any(|arg| arg == "dependency:sources"));
        let gradle_module =
            build_tool_command(root, BuildToolKind::Gradle, "module:app::test", &options);
        assert_eq!(gradle_module.args, [":app:test", "--offline", "-x", "test"]);
    }

    #[test]
    fn parses_package_json_scripts_in_priority_and_alphabetical_order() {
        let json = r#"{
            "name": "web-app",
            "scripts": {
                "storybook": "storybook dev -p 6006",
                "lint": "eslint .",
                "codegen": "graphql-codegen",
                "typecheck": "tsc --noEmit",
                "build": "vite build",
                "test": "vitest run",
                "format": "prettier --write .",
                "start": "vite preview",
                "dev": "vite",
                "empty": "   "
            }
        }"#;
        let scripts = parse_package_json_scripts_from_str(json);
        let names: Vec<&str> = scripts.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "dev",
                "start",
                "build",
                "test",
                "lint",
                "typecheck",
                "codegen",
                "format",
                "storybook",
            ]
        );
        assert_eq!(scripts[0].command, "vite");
    }

    #[test]
    fn parses_react_project_into_build_tool_tree_with_runnable_scripts() {
        let tmp = tempfile::tempdir().expect("create temp react project");
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{
                "name": "react-dashboard",
                "scripts": {
                    "lint": "eslint .",
                    "dev": "vite",
                    "build": "vite build",
                    "test": "vitest"
                },
                "dependencies": {
                    "react": "^19.0.0"
                }
            }"#,
        )
        .expect("write package.json");
        std::fs::write(tmp.path().join("pnpm-lock.yaml"), "").expect("write lockfile");

        let project = parse_build_tool_project(tmp.path()).expect("Node project");
        assert_eq!(project.tool, BuildToolKind::Node);
        assert_eq!(project.name, "react-dashboard");

        let scripts_section = project
            .sections
            .iter()
            .find(|section| section.name == "Scripts")
            .expect("Scripts section");
        let script_names: Vec<&str> = scripts_section
            .children
            .iter()
            .map(|node| node.name.as_str())
            .collect();
        assert_eq!(script_names, ["dev", "build", "test", "lint"]);
        assert!(scripts_section.children.iter().all(|node| node.runnable));

        let cmd = build_tool_command(
            tmp.path(),
            BuildToolKind::Node,
            "build",
            &BuildCommandOptions::default(),
        );
        assert_eq!(cmd.program, Path::new("pnpm"));
        assert_eq!(cmd.args, ["run", "build"]);
    }

    #[test]
    fn build_node_script_launch_applies_package_manager_and_worktree_port_offset() {
        // Vite + pnpm with offset 1 -> 5174 + PORT + `-- --port 5174`
        let vite_dir = tempfile::tempdir().expect("vite dir");
        std::fs::write(
            vite_dir.path().join("package.json"),
            r#"{"scripts":{"dev":"vite","build":"vite build"}}"#,
        )
        .expect("write vite package.json");
        std::fs::write(vite_dir.path().join("pnpm-lock.yaml"), "").expect("write pnpm lock");

        let vite_linked = build_node_script_launch(vite_dir.path(), "dev", Some("vite"), Some(1));
        assert_eq!(vite_linked.command.program, Path::new("pnpm"));
        assert_eq!(
            vite_linked.command.args,
            ["run", "dev", "--", "--port", "5174"]
        );
        assert_eq!(vite_linked.computed_port, Some(5174));
        assert_eq!(
            vite_linked.env.get("PORT").map(String::as_str),
            Some("5174")
        );

        // Primary worktree (no offset) does not inject PORT or --port
        let vite_primary = build_node_script_launch(vite_dir.path(), "dev", Some("vite"), None);
        assert_eq!(vite_primary.command.args, ["run", "dev"]);
        assert_eq!(vite_primary.computed_port, None);
        assert!(!vite_primary.env.contains_key("PORT"));

        // Non-dev script never gets PORT even with offset
        let vite_build =
            build_node_script_launch(vite_dir.path(), "build", Some("vite build"), Some(1));
        assert_eq!(vite_build.command.args, ["run", "build"]);
        assert_eq!(vite_build.computed_port, None);
        assert!(!vite_build.env.contains_key("PORT"));

        // Next.js + yarn with offset 1 -> 3001 + PORT + `--port 3001`
        let next_dir = tempfile::tempdir().expect("next dir");
        std::fs::write(
            next_dir.path().join("package.json"),
            r#"{"scripts":{"dev":"next dev"}}"#,
        )
        .expect("write next package.json");
        std::fs::write(next_dir.path().join("yarn.lock"), "").expect("write yarn lock");

        let next_linked =
            build_node_script_launch(next_dir.path(), "dev", Some("next dev"), Some(1));
        assert_eq!(next_linked.command.program, Path::new("yarn"));
        assert_eq!(next_linked.command.args, ["run", "dev", "--port", "3001"]);
        assert_eq!(next_linked.computed_port, Some(3001));
        assert_eq!(
            next_linked.env.get("PORT").map(String::as_str),
            Some("3001")
        );

        // CRA + bun with offset 2 -> 3002 + PORT only (no --port flag)
        let cra_dir = tempfile::tempdir().expect("cra dir");
        std::fs::write(
            cra_dir.path().join("package.json"),
            r#"{"scripts":{"start":"react-scripts start"}}"#,
        )
        .expect("write cra package.json");
        std::fs::write(cra_dir.path().join("bun.lock"), "").expect("write bun lock");

        let cra_linked = build_node_script_launch(
            cra_dir.path(),
            "start",
            Some("react-scripts start"),
            Some(2),
        );
        assert_eq!(cra_linked.command.program, Path::new("bun"));
        assert_eq!(cra_linked.command.args, ["run", "start"]);
        assert_eq!(cra_linked.computed_port, Some(3002));
        assert_eq!(cra_linked.env.get("PORT").map(String::as_str), Some("3002"));

        // npm fallback with explicit Vite config file
        let npm_dir = tempfile::tempdir().expect("npm dir");
        std::fs::write(
            npm_dir.path().join("package.json"),
            r#"{"scripts":{"dev":"vite"}}"#,
        )
        .expect("write npm package.json");
        let npm_linked = build_node_script_launch(npm_dir.path(), "dev", Some("vite"), Some(3));
        assert_eq!(npm_linked.command.program, Path::new("npm"));
        assert_eq!(
            npm_linked.command.args,
            ["run", "dev", "--", "--port", "5176"]
        );
        assert_eq!(npm_linked.computed_port, Some(5176));
        assert_eq!(npm_linked.env.get("PORT").map(String::as_str), Some("5176"));
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end Gradle Kotlin/Groovy DSL + live tasks verification"
    )]
    fn parses_gradle_multiline_settings_grouped_dependencies_kotlin_dsl_and_live_tasks() {
        let dir = tempfile::tempdir().expect("gradle temp dir");
        let root = dir.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            "rootProject.name = \"orders-platform\"\ninclude(\n    \":backend\",\n    \":shared\",\n)\n",
        )
        .unwrap();
        std::fs::write(
            root.join("build.gradle.kts"),
            r#"
plugins {
    kotlin("jvm") version "2.1.0"
    id("org.springframework.boot") version "3.4.0"
    java
}
repositories {
    mavenCentral()
    gradlePluginPortal()
    maven { url = uri("https://repo.spring.io/milestone") }
}
dependencies {
    implementation(platform("org.springframework.boot:spring-boot-dependencies:3.4.0"))
    implementation("org.springframework.boot:spring-boot-starter-web")
    runtimeOnly("org.postgresql:postgresql")
    testImplementation("org.junit.jupiter:junit-jupiter:5.11.0")
    annotationProcessor("org.projectlombok:lombok:1.18.34")
}
"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("backend/build.gradle.kts"), "").unwrap();
        std::fs::create_dir_all(root.join("shared")).unwrap();
        std::fs::write(root.join("shared/build.gradle.kts"), "").unwrap();

        let mut project = parse_build_tool_project(root).expect("gradle project");
        assert_eq!(project.name, "orders-platform");

        // Multi-line includes
        let modules = project
            .sections
            .iter()
            .find(|s| s.name == "Modules")
            .expect("Modules section");
        assert!(modules.children.iter().any(|m| m.name == "backend"));
        assert!(modules.children.iter().any(|m| m.name == "shared"));

        // Grouped dependencies by classpath
        let deps = project
            .sections
            .iter()
            .find(|s| s.name == "Dependencies")
            .expect("Dependencies section");
        assert!(deps.children.iter().any(|g| g.name == "compileClasspath"));
        assert!(deps.children.iter().any(|g| g.name == "runtimeClasspath"));
        assert!(
            deps.children
                .iter()
                .any(|g| g.name == "testCompileClasspath")
        );
        assert!(
            deps.children
                .iter()
                .any(|g| g.name == "annotationProcessor")
        );

        // Kotlin DSL repositories & plugins
        let repos = project
            .sections
            .iter()
            .find(|s| s.name == "Repositories")
            .expect("Repositories section");
        assert!(
            repos
                .children
                .iter()
                .any(|r| r.name == "gradlePluginPortal")
        );
        assert!(
            repos
                .children
                .iter()
                .any(|r| r.name == "https://repo.spring.io/milestone")
        );

        let plugins = project
            .sections
            .iter()
            .find(|s| s.name == "Plugins")
            .expect("Plugins section");
        assert!(
            plugins
                .children
                .iter()
                .any(|p| p.name == "org.jetbrains.kotlin.jvm")
        );

        // Live `./gradlew tasks --all` output parsing & merge
        let live_output = "\
> Task :tasks

Application tasks
-----------------
bootRun - Runs this project as a Spring Boot application.

Verification tasks
------------------
spotlessCheck - Runs spotless formatting checks.
test - Runs the unit tests.

Publishing tasks
----------------
publishToMavenLocal - Publishes all Maven publications.
";
        let discovered = parse_gradle_tasks_output(live_output);
        merge_gradle_live_tasks(&mut project, discovered);

        let tasks = project
            .sections
            .iter()
            .find(|s| s.name == "Tasks")
            .expect("Tasks section");
        assert!(tasks.children.iter().any(|g| {
            g.name == "verification" && g.children.iter().any(|t| t.name == "spotlessCheck")
        }));
        assert!(tasks.children.iter().any(|g| {
            g.name == "publishing" && g.children.iter().any(|t| t.name == "publishToMavenLocal")
        }));
    }

    #[test]
    fn gradle_test_and_debug_commands_support_subprojects_tests_filter_and_debug_jvm() {
        let dir = tempfile::tempdir().expect("gradle cmd dir");
        let root = dir.path();
        std::fs::write(root.join("gradlew"), "#!/bin/sh\n").unwrap();

        let opts = BuildCommandOptions {
            offline: true,
            ..BuildCommandOptions::default()
        };
        let test_cmd = gradle_test_command(
            root,
            Some("module:backend::com.acme.OrderTest#creates"),
            &opts,
        );
        assert_eq!(test_cmd.program, root.join("gradlew"));
        assert_eq!(
            test_cmd.args,
            [
                ":backend:test",
                "--offline",
                "--tests",
                "com.acme.OrderTest.creates"
            ]
        );

        let debug_cmd = gradle_debug_command(root, "module:backend::bootRun", &opts);
        assert_eq!(
            debug_cmd.args,
            [":backend:bootRun", "--offline", "--debug-jvm"]
        );
    }
}
