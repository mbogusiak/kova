//! Maven and Gradle project tree parsing and task command construction.

use std::path::{Path, PathBuf};

use super::BuildSystemKind;

/// Build system represented by the Maven/Gradle tool window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildToolKind {
    /// Apache Maven project.
    Maven,
    /// Gradle project.
    Gradle,
}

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
        BuildSystemKind::Cargo
        | BuildSystemKind::Flutter
        | BuildSystemKind::Dart
        | BuildSystemKind::React
        | BuildSystemKind::Node
        | BuildSystemKind::Unknown => None,
    }
}

/// Parses Maven/Gradle build files into the tool window tree.
#[must_use]
pub fn parse_build_tool_project(root: &Path) -> Option<BuildToolProject> {
    let tool = detect_build_tool(root)?;
    match tool {
        BuildToolKind::Maven => Some(parse_maven(root)),
        BuildToolKind::Gradle => Some(parse_gradle(root)),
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
    let plugins = xml_blocks(&text, "plugin")
        .into_iter()
        .filter_map(|block| {
            let artifact = xml_value(block, "artifactId")?;
            let group = xml_value(block, "groupId")
                .unwrap_or_else(|| "org.apache.maven.plugins".to_owned());
            let version = xml_value(block, "version");
            let name = format!("{artifact} ({group}:{artifact})");
            let prefix = maven_plugin_prefix(&artifact);
            Some(
                BuildTreeNode::branch(
                    &name,
                    xml_blocks(block, "goal")
                        .into_iter()
                        .filter_map(|g| {
                            strip_tags(g).map(|goal| {
                                BuildTreeNode::item(format!("{prefix}:{goal}"), None, true)
                            })
                        })
                        .collect(),
                )
                .with_detail(version),
            )
        })
        .collect();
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
    let repositories = xml_blocks(&text, "repository")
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
    let name = root
        .file_name()
        .map_or_else(|| "Gradle".to_owned(), |n| n.to_string_lossy().into_owned());
    let mut tasks = ["build", "clean", "check", "test", "bootRun", "assemble"]
        .into_iter()
        .map(|t| BuildTreeNode::item(t, None, true))
        .collect::<Vec<_>>();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(task) = trimmed
            .strip_prefix("tasks.register(")
            .or_else(|| trimmed.strip_prefix("task "))
        {
            let name = task
                .trim_start_matches(['\'', '"'])
                .split(['\'', '"', '(', ' ', ':'])
                .next()
                .unwrap_or_default();
            if !name.is_empty() && !tasks.iter().any(|t| t.name == name) {
                tasks.push(BuildTreeNode::item(name, None, true));
            }
        }
    }
    let dependencies = gradle_dependencies(&text);
    let repositories = gradle_repositories(&text);
    let plugins = gradle_plugins(&text);
    let modules = gradle_modules(root, &text);
    let mut sections = vec![
        BuildTreeNode::branch("Tasks", tasks),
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

fn gradle_modules(root: &Path, build_file: &str) -> Vec<BuildTreeNode> {
    let settings = ["settings.gradle.kts", "settings.gradle"]
        .into_iter()
        .map(|file| root.join(file))
        .find(|path| path.is_file())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    let mut included = settings
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            line.strip_prefix("include")
        })
        .flat_map(|rest| {
            rest.trim_start_matches([' ', '('])
                .trim_end_matches([')', ' '])
                .split(',')
                .map(|entry| {
                    entry
                        .trim_matches([' ', '\'', '"'])
                        .trim_start_matches(':')
                        .replace(':', "/")
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    if build_file.trim().starts_with("include(") {
        included.extend(
            build_file
                .lines()
                .filter_map(|line| line.trim().strip_prefix("include("))
                .flat_map(|rest| {
                    rest.trim_end_matches(')')
                        .split(',')
                        .map(|entry| {
                            entry
                                .trim_matches([' ', '\'', '"'])
                                .trim_start_matches(':')
                                .replace(':', "/")
                        })
                        .collect::<Vec<_>>()
                }),
        );
    }
    included
        .into_iter()
        .filter(|module| !module.is_empty())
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

fn gradle_dependencies(text: &str) -> Vec<BuildTreeNode> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (configuration, rest) = if let Some((configuration, rest)) = line.split_once('(') {
                (configuration, rest.trim_matches([')', ' ']))
            } else {
                let (configuration, rest) = line.split_once(char::is_whitespace)?;
                (configuration, rest)
            };
            if !matches!(
                configuration,
                "implementation"
                    | "api"
                    | "compileOnly"
                    | "runtimeOnly"
                    | "testImplementation"
                    | "testRuntimeOnly"
            ) {
                return None;
            }
            let coordinate = rest.trim_matches([')', '\'', '"', ' ']);
            Some(BuildTreeNode::item(
                coordinate,
                Some(configuration.to_owned()),
                false,
            ))
        })
        .collect()
}

fn gradle_repositories(text: &str) -> Vec<BuildTreeNode> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            ["mavenCentral()", "google()", "mavenLocal()"]
                .contains(&line)
                .then(|| BuildTreeNode::item(line.trim_end_matches("()"), None, false))
                .or_else(|| {
                    line.strip_prefix("url ").map(|url| {
                        BuildTreeNode::item(url.trim_matches(['\'', '"', ' ']), None, false)
                    })
                })
        })
        .collect()
}

fn gradle_plugins(text: &str) -> Vec<BuildTreeNode> {
    let mut in_plugins = false;
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.starts_with("plugins {") {
                in_plugins = true;
                return None;
            }
            if in_plugins && line.starts_with('}') {
                in_plugins = false;
                return None;
            }
            if !in_plugins {
                return None;
            }
            let id = line
                .strip_prefix("id(")
                .or_else(|| line.strip_prefix("id "))?;
            let id = id
                .split_once(')')
                .map_or(id, |(value, _)| value)
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_matches(['\'', '"', ' ', '(']);
            (!id.is_empty()).then(|| BuildTreeNode::item(id, None, false))
        })
        .collect()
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

/// Builds a safe wrapper command for a selected Maven goal or Gradle task.
#[must_use]
pub fn build_tool_command(
    root: &Path,
    tool: BuildToolKind,
    target: &str,
    options: &BuildCommandOptions,
) -> BuildToolCommand {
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
        assert!(
            project
                .sections
                .iter()
                .any(|s| s.name == "Tasks" && s.children.iter().any(|n| n.name == "hello"))
        );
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
}
