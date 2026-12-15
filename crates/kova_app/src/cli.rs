//! Minimal, dependency-free command-line parser for the `kova` launcher (`KOVA-016`).
//!
//! Supported forms:
//!
//! ```text
//! kova [OPTIONS] [FILE[:LINE[:COLUMN]] | PROJECT_DIR]
//!   --config-dir <DIR>        override the configuration directory (`KOVA_CONFIG_HOME`)
//!   -h, --help                print help and exit
//!   -V, --version             print version and exit
//!   --probe-startup           exit after the first frame (startup probe)
//!   --assert-startup-budget   fail when Phase 0 startup budgets are exceeded
//! ```
//!
//! The parser performs no allocation-heavy work and at most one `stat` per positional
//! argument (to disambiguate `name:12` file names from `FILE:LINE` suffixes), so it has
//! no measurable effect on the `< 120 ms` cold-start budget.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Flag that exits after the first frame (handled by [`crate::AppLaunchOptions`]).
pub const PROBE_STARTUP_FLAG: &str = "--probe-startup";
/// Flag that enforces startup budgets (handled by [`crate::AppLaunchOptions`]).
pub const ASSERT_BUDGET_FLAG: &str = "--assert-startup-budget";

const CONFIG_DIR_FLAG: &str = "--config-dir";

/// A file requested on the command line with an optional 1-based cursor position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTarget {
    /// File path exactly as given (relative paths resolve against the working directory).
    pub path: PathBuf,
    /// Optional 1-based line number.
    pub line: Option<usize>,
    /// Optional 1-based column number (characters).
    pub column: Option<usize>,
}

impl FileTarget {
    /// Creates a target without a cursor position.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            line: None,
            column: None,
        }
    }
}

/// Parsed launcher command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    /// Open the editor window, optionally with a file and a configuration directory override.
    Open {
        /// File to open (`None` opens an empty *Untitled* buffer).
        target: Option<FileTarget>,
        /// Explicit configuration directory (`--config-dir`).
        config_dir_override: Option<PathBuf>,
    },
    /// Open the Git diff view for an optional file in a running Kova instance (`KOVA-143`).
    Diff {
        /// Optional file path to diff (defaults to active file).
        path: Option<PathBuf>,
    },
    /// Deliver an explicit attention notification to a running Kova instance (`KOVA-143`).
    Notify {
        /// Notification message shown in the IDE and attention queue.
        message: String,
    },
    /// Query live status of the running Kova instance (`KOVA-143`).
    Status {
        /// Emit machine-readable JSON instead of human-readable text.
        json: bool,
    },
    /// Run the Model Context Protocol (`stdio`) server bridging agents to Kova (`KOVA-144`).
    Mcp,
    /// Query current LSP/compiler diagnostics (`KOVA-147`).
    Diag {
        /// Emit machine-readable JSON instead of human-readable lines.
        json: bool,
        /// Optional file path substring filter.
        file: Option<String>,
    },
    /// Execute a named (or default) Run Configuration (`KOVA-147`).
    Run {
        /// Optional configuration name or substring.
        name: Option<String>,
    },
    /// Print trailing lines from the Run/Build output panel (`KOVA-147`).
    Logs {
        /// Number of trailing lines to print (default 100).
        tail: usize,
        /// Show only error / stderr lines.
        only_errors: bool,
    },
    /// List worktrees in the active project (`KOVA-147`).
    WtList {
        /// Emit machine-readable JSON.
        json: bool,
    },
    /// Switch to a worktree matching `branch` (`KOVA-147`).
    WtSwitch {
        /// Target branch name or substring.
        branch: String,
    },
    /// Install a `kova` CLI symlink into `PATH` (default `~/.local/bin`) (`KOVA-150`).
    InstallCli {
        /// Optional target directory override (`--dir <DIR>`).
        dir: Option<PathBuf>,
    },
    /// Register `kova mcp` in Claude Code, Gemini CLI, and Codex CLI (`KOVA-150`).
    InstallMcp,
    /// Install the `kova-ide` agent skill into `~/.agents/skills` and `~/.claude/skills`.
    InstallSkills,
    /// Register Kova notification and auto-checkpoint hooks in Claude Code (`~/.claude/settings.json`).
    InstallHooks,
    /// Create, list, or restore lightweight local Shadow Checkpoints (`KOVA-157`).
    Checkpoint {
        /// Optional label for the checkpoint.
        label: Option<String>,
        /// Skip creating a checkpoint if the latest one is newer than this many seconds.
        debounce_secs: Option<u64>,
        /// List existing checkpoints instead of creating a new one.
        list: bool,
        /// Restore the most recent checkpoint instead of creating a new one.
        restore: bool,
    },
    /// Print usage and exit with code `0`.
    PrintHelp,
    /// Print the package version and exit with code `0`.
    PrintVersion,
}

/// Errors produced by [`parse_args`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CliParseError {
    /// An option starting with `-` is not recognized.
    #[error("unknown option `{0}` (see `kova --help`)")]
    UnknownOption(String),
    /// An option that requires a value was given without one.
    #[error("option `{0}` requires a value")]
    MissingValue(&'static str),
    /// More than one file was given (multi-tab opening lands in Phase 1).
    #[error("only one file can be opened in Phase 0 (unexpected `{0}`)")]
    UnexpectedArgument(String),
    /// An argument is not valid Unicode.
    #[error("argument is not valid UTF-8: {0}")]
    NonUtf8Argument(String),
}

/// Parses process arguments (including the program name in position `0`).
///
/// # Errors
///
/// Returns [`CliParseError`] for unknown options, missing option values, more than one
/// positional file, or arguments that are not valid UTF-8.
pub fn parse_args<I, S>(args: I) -> Result<CliCommand, CliParseError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    parse_args_with(args, Path::exists)
}

/// Same as [`parse_args`] with an injected `exists` predicate (deterministic tests).
///
/// # Errors
///
/// See [`parse_args`].
#[allow(
    clippy::too_many_lines,
    reason = "parses all top-level CLI subcommands and legacy file-opening flags in one pass"
)]
pub fn parse_args_with<I, S, F>(args: I, exists: F) -> Result<CliCommand, CliParseError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
    F: Fn(&Path) -> bool,
{
    let mut iter = args.into_iter().map(Into::into).skip(1).peekable();
    if let Some(first_raw) = iter.peek()
        && let Some(first) = first_raw.to_str()
    {
        match first {
            "diff" => {
                iter.next();
                let mut path = None;
                for raw in iter {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    if arg == "-h" || arg == "--help" {
                        return Ok(CliCommand::PrintHelp);
                    }
                    if path.is_some() {
                        return Err(CliParseError::UnexpectedArgument(arg));
                    }
                    path = Some(PathBuf::from(arg));
                }
                return Ok(CliCommand::Diff { path });
            }
            "notify" => {
                iter.next();
                let mut parts = Vec::new();
                for raw in iter {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    if parts.is_empty() && (arg == "-h" || arg == "--help") {
                        return Ok(CliCommand::PrintHelp);
                    }
                    parts.push(arg);
                }
                if parts.is_empty() {
                    return Err(CliParseError::MissingValue("notify <MESSAGE>"));
                }
                return Ok(CliCommand::Notify {
                    message: parts.join(" "),
                });
            }
            "status" => {
                iter.next();
                let mut json = false;
                for raw in iter {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    match arg.as_str() {
                        "--json" => json = true,
                        "-h" | "--help" => return Ok(CliCommand::PrintHelp),
                        other => return Err(CliParseError::UnknownOption(other.to_owned())),
                    }
                }
                return Ok(CliCommand::Status { json });
            }
            "mcp" => {
                iter.next();
                if let Some(raw) = iter.next() {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    if arg == "-h" || arg == "--help" {
                        return Ok(CliCommand::PrintHelp);
                    }
                    return Err(CliParseError::UnknownOption(arg));
                }
                return Ok(CliCommand::Mcp);
            }
            "diag" => {
                iter.next();
                let mut json = false;
                let mut file = None;
                for raw in iter {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    match arg.as_str() {
                        "--json" => json = true,
                        "-h" | "--help" => return Ok(CliCommand::PrintHelp),
                        other if other.starts_with('-') => {
                            return Err(CliParseError::UnknownOption(other.to_owned()));
                        }
                        other => {
                            if file.is_some() {
                                return Err(CliParseError::UnexpectedArgument(other.to_owned()));
                            }
                            file = Some(other.to_owned());
                        }
                    }
                }
                return Ok(CliCommand::Diag { json, file });
            }
            "run" => {
                iter.next();
                let mut parts = Vec::new();
                for raw in iter {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    if parts.is_empty() && (arg == "-h" || arg == "--help") {
                        return Ok(CliCommand::PrintHelp);
                    }
                    parts.push(arg);
                }
                let name = (!parts.is_empty()).then(|| parts.join(" "));
                return Ok(CliCommand::Run { name });
            }
            "logs" => {
                iter.next();
                let mut tail = 100_usize;
                let mut only_errors = false;
                while let Some(raw) = iter.next() {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    match arg.as_str() {
                        "--errors" => only_errors = true,
                        "--tail" => {
                            let val = iter
                                .next()
                                .ok_or(CliParseError::MissingValue("--tail"))?
                                .into_string()
                                .map_err(|os| {
                                    CliParseError::NonUtf8Argument(
                                        os.to_string_lossy().into_owned(),
                                    )
                                })?;
                            tail = val
                                .parse::<usize>()
                                .map_err(|_| CliParseError::UnknownOption(val))?;
                        }
                        "-h" | "--help" => return Ok(CliCommand::PrintHelp),
                        other => return Err(CliParseError::UnknownOption(other.to_owned())),
                    }
                }
                return Ok(CliCommand::Logs { tail, only_errors });
            }
            "wt" => {
                iter.next();
                let Some(sub_raw) = iter.next() else {
                    return Ok(CliCommand::WtList { json: false });
                };
                let sub = sub_raw.into_string().map_err(|os| {
                    CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                })?;
                match sub.as_str() {
                    "list" | "ls" => {
                        let mut json = false;
                        for raw in iter {
                            let arg = raw.into_string().map_err(|os| {
                                CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                            })?;
                            match arg.as_str() {
                                "--json" => json = true,
                                "-h" | "--help" => return Ok(CliCommand::PrintHelp),
                                other => {
                                    return Err(CliParseError::UnknownOption(other.to_owned()));
                                }
                            }
                        }
                        return Ok(CliCommand::WtList { json });
                    }
                    "switch" | "sw" => {
                        let branch = iter
                            .next()
                            .ok_or(CliParseError::MissingValue("wt switch <BRANCH>"))?
                            .into_string()
                            .map_err(|os| {
                                CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                            })?;
                        return Ok(CliCommand::WtSwitch { branch });
                    }
                    "-h" | "--help" => return Ok(CliCommand::PrintHelp),
                    other => return Err(CliParseError::UnknownOption(other.to_owned())),
                }
            }
            "install-cli" => {
                iter.next();
                let mut dir = None;
                while let Some(raw) = iter.next() {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    match arg.as_str() {
                        "--dir" => {
                            let val = iter.next().ok_or(CliParseError::MissingValue("--dir"))?;
                            dir = Some(PathBuf::from(val));
                        }
                        "-h" | "--help" => return Ok(CliCommand::PrintHelp),
                        other => return Err(CliParseError::UnknownOption(other.to_owned())),
                    }
                }
                return Ok(CliCommand::InstallCli { dir });
            }
            "install-mcp" => {
                iter.next();
                if let Some(raw) = iter.next() {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    if arg == "-h" || arg == "--help" {
                        return Ok(CliCommand::PrintHelp);
                    }
                    return Err(CliParseError::UnknownOption(arg));
                }
                return Ok(CliCommand::InstallMcp);
            }
            "install-skills" => {
                iter.next();
                if let Some(raw) = iter.next() {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    if arg == "-h" || arg == "--help" {
                        return Ok(CliCommand::PrintHelp);
                    }
                    return Err(CliParseError::UnknownOption(arg));
                }
                return Ok(CliCommand::InstallSkills);
            }
            "install-hooks" => {
                iter.next();
                if let Some(raw) = iter.next() {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    if arg == "-h" || arg == "--help" {
                        return Ok(CliCommand::PrintHelp);
                    }
                    return Err(CliParseError::UnknownOption(arg));
                }
                return Ok(CliCommand::InstallHooks);
            }
            "checkpoint" => {
                iter.next();
                let mut label = None;
                let mut debounce_secs = None;
                let mut list = false;
                let mut restore = false;
                while let Some(raw) = iter.next() {
                    let arg = raw.into_string().map_err(|os| {
                        CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned())
                    })?;
                    match arg.as_str() {
                        "--list" => list = true,
                        "--restore" => restore = true,
                        "--label" => {
                            let val = iter
                                .next()
                                .ok_or(CliParseError::MissingValue("--label"))?
                                .into_string()
                                .map_err(|os| {
                                    CliParseError::NonUtf8Argument(
                                        os.to_string_lossy().into_owned(),
                                    )
                                })?;
                            label = Some(val);
                        }
                        "--debounce" => {
                            let val = iter
                                .next()
                                .ok_or(CliParseError::MissingValue("--debounce"))?
                                .into_string()
                                .map_err(|os| {
                                    CliParseError::NonUtf8Argument(
                                        os.to_string_lossy().into_owned(),
                                    )
                                })?;
                            debounce_secs = Some(
                                val.parse::<u64>()
                                    .map_err(|_| CliParseError::UnknownOption(val))?,
                            );
                        }
                        "-h" | "--help" => return Ok(CliCommand::PrintHelp),
                        other => return Err(CliParseError::UnknownOption(other.to_owned())),
                    }
                }
                return Ok(CliCommand::Checkpoint {
                    label,
                    debounce_secs,
                    list,
                    restore,
                });
            }
            _ => {}
        }
    }

    let mut target: Option<FileTarget> = None;
    let mut config_dir_override = None;
    let mut positional_only = false;

    while let Some(raw) = iter.next() {
        let arg = raw
            .into_string()
            .map_err(|os| CliParseError::NonUtf8Argument(os.to_string_lossy().into_owned()))?;

        if !positional_only && arg.starts_with('-') && arg != "-" {
            match arg.as_str() {
                "--" => positional_only = true,
                "-h" | "--help" => return Ok(CliCommand::PrintHelp),
                "-V" | "--version" => return Ok(CliCommand::PrintVersion),
                PROBE_STARTUP_FLAG | ASSERT_BUDGET_FLAG => {}
                CONFIG_DIR_FLAG => {
                    let value = iter
                        .next()
                        .ok_or(CliParseError::MissingValue(CONFIG_DIR_FLAG))?;
                    config_dir_override = Some(PathBuf::from(value));
                }
                other => match other.strip_prefix("--config-dir=") {
                    Some("") => return Err(CliParseError::MissingValue(CONFIG_DIR_FLAG)),
                    Some(value) => config_dir_override = Some(PathBuf::from(value)),
                    None => return Err(CliParseError::UnknownOption(other.to_owned())),
                },
            }
            continue;
        }

        if target.is_some() {
            return Err(CliParseError::UnexpectedArgument(arg));
        }
        target = Some(parse_file_target(&arg, &exists));
    }

    Ok(CliCommand::Open {
        target,
        config_dir_override,
    })
}

/// Splits `FILE[:LINE[:COLUMN]]`, preferring an existing file whose name contains colons.
#[must_use]
pub fn parse_file_target<F>(arg: &str, exists: F) -> FileTarget
where
    F: Fn(&Path) -> bool,
{
    if exists(Path::new(arg)) {
        return FileTarget::new(arg);
    }

    // `path:LINE:COLUMN`
    if let Some((rest, col)) = split_numeric_suffix(arg)
        && let Some((path, line)) = split_numeric_suffix(rest)
    {
        return FileTarget {
            path: PathBuf::from(path),
            line: Some(line),
            column: Some(col),
        };
    }
    // `path:LINE`
    if let Some((path, line)) = split_numeric_suffix(arg) {
        return FileTarget {
            path: PathBuf::from(path),
            line: Some(line),
            column: None,
        };
    }
    FileTarget::new(arg)
}

fn split_numeric_suffix(arg: &str) -> Option<(&str, usize)> {
    let (head, tail) = arg.rsplit_once(':')?;
    if head.is_empty() || tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    tail.parse().ok().map(|n| (head, n))
}

/// Human-readable usage text printed by `kova --help`.
#[must_use]
pub fn help_text() -> String {
    format!(
        "Kova IDE {version}\n\
         \n\
         Usage: kova [OPTIONS] [FILE[:LINE[:COLUMN]] | PROJECT_DIR]\n\
                kova diff [FILE]\n\
                kova notify <MESSAGE>\n\
                kova status [--json]\n\
                kova diag [--json] [FILE]\n\
                kova run [CONFIG_NAME]\n\
                kova logs [--tail N] [--errors]\n\
                kova wt list [--json] | switch <BRANCH>\n\
                kova mcp\n\
                kova install-cli [--dir <DIR>]\n\
                kova install-mcp\n\
         \n\
         Arguments:\n\
         \x20 [FILE[:LINE[:COLUMN]]]   File to open; LINE and COLUMN are 1-based\n\
         \x20 [PROJECT_DIR]            Directory to open as the project\n\
         \n\
         Options:\n\
         \x20 --config-dir <DIR>       Configuration directory (default: $KOVA_CONFIG_HOME,\n\
         \x20                          $XDG_CONFIG_HOME/kova or ~/.config/kova)\n\
         \x20 --probe-startup          Exit after the first frame and print startup metrics\n\
         \x20 --assert-startup-budget  Exit with failure when startup budgets are exceeded\n\
         \x20 -h, --help               Print help\n\
         \x20 -V, --version            Print version",
        version = env!("CARGO_PKG_VERSION")
    )
}

/// Version line printed by `kova --version`.
#[must_use]
pub fn version_text() -> String {
    format!("kova {}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliCommand, CliParseError> {
        let mut full = vec!["kova"];
        full.extend_from_slice(args);
        parse_args_with(full, |_| false)
    }

    fn open(target: Option<FileTarget>, config: Option<&str>) -> CliCommand {
        CliCommand::Open {
            target,
            config_dir_override: config.map(PathBuf::from),
        }
    }

    #[test]
    fn no_arguments_opens_untitled() {
        assert_eq!(parse(&[]), Ok(open(None, None)));
    }

    #[test]
    fn plain_path_and_positions() {
        assert_eq!(
            parse(&["src/Main.java"]),
            Ok(open(Some(FileTarget::new("src/Main.java")), None))
        );
        assert_eq!(
            parse(&["src/Main.java:42"]),
            Ok(open(
                Some(FileTarget {
                    path: "src/Main.java".into(),
                    line: Some(42),
                    column: None
                }),
                None
            ))
        );
        assert_eq!(
            parse(&["src/Main.java:42:10"]),
            Ok(open(
                Some(FileTarget {
                    path: "src/Main.java".into(),
                    line: Some(42),
                    column: Some(10)
                }),
                None
            ))
        );
    }

    #[test]
    fn paths_with_spaces_and_non_numeric_colons_are_kept() {
        assert_eq!(
            parse(&["My Project/Main.java"]),
            Ok(open(Some(FileTarget::new("My Project/Main.java")), None))
        );
        assert_eq!(
            parse(&["notes:draft.txt"]),
            Ok(open(Some(FileTarget::new("notes:draft.txt")), None))
        );
        assert_eq!(
            parse(&["C:\\src\\Main.java:7"]),
            Ok(open(
                Some(FileTarget {
                    path: "C:\\src\\Main.java".into(),
                    line: Some(7),
                    column: None
                }),
                None
            ))
        );
        assert_eq!(
            parse(&[":12"]),
            Ok(open(Some(FileTarget::new(":12")), None))
        );
    }

    #[test]
    fn existing_file_with_numeric_suffix_wins_over_position() {
        let cmd = parse_args_with(["kova", "log:2024"], |p| p == Path::new("log:2024"));
        assert_eq!(cmd, Ok(open(Some(FileTarget::new("log:2024")), None)));
    }

    #[test]
    fn config_dir_help_version_and_budget_flags() {
        assert_eq!(
            parse(&["--config-dir", "/tmp/kova-cfg", "a.java"]),
            Ok(open(Some(FileTarget::new("a.java")), Some("/tmp/kova-cfg")))
        );
        assert_eq!(
            parse(&["--config-dir=/tmp/x"]),
            Ok(open(None, Some("/tmp/x")))
        );
        assert_eq!(parse(&["--help"]), Ok(CliCommand::PrintHelp));
        assert_eq!(parse(&["-h", "x"]), Ok(CliCommand::PrintHelp));
        assert_eq!(parse(&["-V"]), Ok(CliCommand::PrintVersion));
        assert_eq!(parse(&["--version"]), Ok(CliCommand::PrintVersion));
        assert_eq!(
            parse(&[PROBE_STARTUP_FLAG, ASSERT_BUDGET_FLAG]),
            Ok(open(None, None))
        );
        assert_eq!(
            parse(&["--", "-weird.java"]),
            Ok(open(Some(FileTarget::new("-weird.java")), None))
        );
    }

    #[test]
    fn rejects_unknown_flags_missing_values_and_extra_files() {
        assert_eq!(
            parse(&["--frobnicate"]),
            Err(CliParseError::UnknownOption("--frobnicate".into()))
        );
        assert_eq!(
            parse(&["--config-dir"]),
            Err(CliParseError::MissingValue("--config-dir"))
        );
        assert_eq!(
            parse(&["--config-dir="]),
            Err(CliParseError::MissingValue("--config-dir"))
        );
        assert_eq!(
            parse(&["a.java", "b.java"]),
            Err(CliParseError::UnexpectedArgument("b.java".into()))
        );
    }

    #[test]
    fn parses_diff_notify_and_status_subcommands() {
        assert_eq!(parse(&["diff"]), Ok(CliCommand::Diff { path: None }));
        assert_eq!(
            parse(&["diff", "src/App.tsx"]),
            Ok(CliCommand::Diff {
                path: Some(PathBuf::from("src/App.tsx")),
            })
        );
        assert_eq!(
            parse(&["notify", "Waiting", "for", "approval"]),
            Ok(CliCommand::Notify {
                message: "Waiting for approval".into(),
            })
        );
        assert_eq!(
            parse(&["notify"]),
            Err(CliParseError::MissingValue("notify <MESSAGE>"))
        );
        assert_eq!(parse(&["status"]), Ok(CliCommand::Status { json: false }));
        assert_eq!(
            parse(&["status", "--json"]),
            Ok(CliCommand::Status { json: true })
        );
        assert_eq!(parse(&["mcp"]), Ok(CliCommand::Mcp));
        assert_eq!(
            parse(&["diag", "--json", "Main.java"]),
            Ok(CliCommand::Diag {
                json: true,
                file: Some("Main.java".into()),
            })
        );
        assert_eq!(
            parse(&["run", "backend", "bootRun"]),
            Ok(CliCommand::Run {
                name: Some("backend bootRun".into()),
            })
        );
        assert_eq!(
            parse(&["logs", "--tail", "50", "--errors"]),
            Ok(CliCommand::Logs {
                tail: 50,
                only_errors: true,
            })
        );
        assert_eq!(
            parse(&["wt", "list", "--json"]),
            Ok(CliCommand::WtList { json: true })
        );
        assert_eq!(
            parse(&["wt", "switch", "feat/demo"]),
            Ok(CliCommand::WtSwitch {
                branch: "feat/demo".into(),
            })
        );
        assert_eq!(
            parse(&["install-cli", "--dir", "/usr/local/bin"]),
            Ok(CliCommand::InstallCli {
                dir: Some(PathBuf::from("/usr/local/bin")),
            })
        );
        assert_eq!(parse(&["install-mcp"]), Ok(CliCommand::InstallMcp));
    }

    #[test]
    fn help_and_version_mention_package_version() {
        assert!(help_text().contains(env!("CARGO_PKG_VERSION")));
        assert!(help_text().contains("--config-dir"));
        assert_eq!(
            version_text(),
            format!("kova {}", env!("CARGO_PKG_VERSION"))
        );
    }
}
