//! CLI `PATH` symlink installer (`kova install-cli`) and 1-click MCP client registration
//! (`kova install-mcp`) for Claude Code, Gemini CLI, and Codex CLI (`KOVA-150`).

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// Installs (or updates) a `kova` symlink in `target_dir` (default `~/.local/bin`) pointing to
/// the current executable (`KOVA-150`).
///
/// # Errors
///
/// Returns an error if the home directory, executable path, or symlink creation fails.
#[cfg(unix)]
pub fn install_cli_symlink(target_dir: Option<&Path>) -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("Failed to locate current kova binary: {err}"))?;
    let dir = match target_dir {
        Some(d) => d.to_path_buf(),
        None => default_local_bin_dir()?,
    };
    install_cli_symlink_at(&exe, &dir)
}

#[cfg(unix)]
fn install_cli_symlink_at(exe: &Path, dir: &Path) -> Result<String, String> {
    use std::os::unix::fs::symlink;

    std::fs::create_dir_all(dir)
        .map_err(|err| format!("Failed to create {}: {err}", dir.display()))?;
    let link_path = dir.join("kova");
    if link_path.symlink_metadata().is_ok() {
        std::fs::remove_file(&link_path)
            .map_err(|err| format!("Failed to replace existing {}: {err}", link_path.display()))?;
    }
    symlink(exe, &link_path).map_err(|err| {
        format!(
            "Failed to create symlink {} -> {}: {err}",
            link_path.display(),
            exe.display()
        )
    })?;

    let in_path = std::env::var_os("PATH")
        .is_some_and(|raw| std::env::split_paths(&raw).any(|entry| entry == dir));
    let mut msg = format!("Installed {} -> {}", link_path.display(), exe.display());
    if !in_path {
        use std::fmt::Write as _;
        let _ = write!(
            msg,
            "\nNote: add `{}` to your shell PATH (e.g. export PATH=\"{}:$PATH\")",
            dir.display(),
            dir.display()
        );
    }
    Ok(msg)
}

/// Registers the `kova` MCP server (`kova mcp`) in Claude Code (`~/.claude.json`), Gemini CLI
/// (`~/.gemini/settings.json`), and Codex CLI (`~/.codex/config.toml`) (`KOVA-150`).
///
/// Preserves all existing entries and creates parent directories as needed.
///
/// # Errors
///
/// Returns an error if the user's home directory cannot be resolved or a config file cannot
/// be written.
pub fn register_mcp_clients() -> Result<String, String> {
    let home = home_dir()?;
    let kova_bin = resolve_installed_or_current_kova(&home);
    let report = register_mcp_clients_in_home(&home, &kova_bin)?;
    Ok(report.join("\n"))
}

fn register_mcp_clients_in_home(home: &Path, kova_bin: &Path) -> Result<Vec<String>, String> {
    let command = kova_bin.display().to_string();
    let mut report = Vec::new();

    // 1. Claude Code (`~/.claude.json`)
    let claude_path = home.join(".claude.json");
    upsert_json_mcp_server(&claude_path, &command)?;
    report.push(format!("Registered Kova MCP in {}", claude_path.display()));

    // 2. Gemini CLI (`~/.gemini/settings.json`)
    let gemini_path = home.join(".gemini").join("settings.json");
    upsert_json_mcp_server(&gemini_path, &command)?;
    report.push(format!("Registered Kova MCP in {}", gemini_path.display()));

    // 3. Codex CLI (`~/.codex/config.toml`)
    let codex_path = home.join(".codex").join("config.toml");
    upsert_codex_toml_mcp_server(&codex_path, &command)?;
    report.push(format!("Registered Kova MCP in {}", codex_path.display()));

    Ok(report)
}

fn upsert_json_mcp_server(path: &Path, command: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create {}: {err}", parent.display()))?;
    }
    let mut root: Value = if path.is_file() {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
        if text.trim().is_empty() {
            Value::Object(Map::new())
        } else {
            serde_json::from_str(&text)
                .map_err(|err| format!("Invalid JSON in {}: {err}", path.display()))?
        }
    } else {
        Value::Object(Map::new())
    };

    let obj = root
        .as_object_mut()
        .ok_or_else(|| format!("Expected top-level JSON object in {}", path.display()))?;
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("Expected `mcpServers` object in {}", path.display()))?;
    servers.insert(
        "kova".to_owned(),
        json!({
            "command": command,
            "args": ["mcp"]
        }),
    );

    let encoded = serde_json::to_string_pretty(&root)
        .map_err(|err| format!("Failed to serialize {}: {err}", path.display()))?;
    std::fs::write(path, format!("{encoded}\n"))
        .map_err(|err| format!("Failed to write {}: {err}", path.display()))
}

fn upsert_codex_toml_mcp_server(path: &Path, command: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create {}: {err}", parent.display()))?;
    }
    let existing = if path.is_file() {
        std::fs::read_to_string(path)
            .map_err(|err| format!("Failed to read {}: {err}", path.display()))?
    } else {
        String::new()
    };
    if existing.contains("[mcp_servers.kova]") {
        return Ok(());
    }
    let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
    let block = format!(
        "{}[mcp_servers.kova]\ncommand = \"{escaped}\"\nargs = [\"mcp\"]\n",
        if existing.is_empty() || existing.ends_with("\n\n") {
            ""
        } else if existing.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        }
    );
    let mut updated = existing;
    updated.push_str(&block);
    std::fs::write(path, updated)
        .map_err(|err| format!("Failed to write {}: {err}", path.display()))
}

/// Concise `kova-ide` agent skill teaching Claude Code, Gemini CLI, and Codex CLI how to use
/// Kova's MCP server and CLI tools effectively.
const KOVA_IDE_SKILL_MD: &str = r"---
name: kova-ide
description: Use Kova IDE's warm LSP, Run/Debug, Database schema, Batch Review, and Shadow Checkpoint tools via the `kova` MCP server and CLI instead of blind grep or full rebuilds.
---

# Kova IDE Agent Workflow

When running inside Kova IDE (`KOVA_SOCKET` / `kova` MCP server available), prefer Kova's live IDE state over guessing or running slow full builds:

1. **Diagnostics & Navigation (LSP)**
   - After editing code, call `get_diagnostics` (or `kova diag --json <file>`) before running full builds to catch compile/type errors immediately.
   - Use `find_symbol`, `find_references`, and `go_to_definition` instead of broad text search for Java, TypeScript/React, Dart/Flutter, and Rust symbols.
   - Use `rename_symbol` for workspace-wide semantic renames.

2. **Database & Migrations**
   - Before writing JPA entities, SQL queries, or Flyway/Liquibase migrations, call `list_datasources` and `get_schema_ddl` to inspect exact table, column, and index definitions.
   - Use `run_readonly_sql` to inspect data or explain plans (respects `PROD · READ-ONLY` guardrails).

3. **Run, Tests & Debugging**
   - Use `list_run_configs`, `run_config`, and `run_tests` instead of guessing Gradle/Maven/pnpm flags.
   - When fixing runtime or test failures, read `get_run_logs` and `get_debug_state` (active stack frames and variables).

4. **Review & Safety**
   - When the user asks to address review notes, call `get_review_comments` to fetch the active worktree's Batch Review basket.
   - After completing a meaningful change, call `open_diff` on key files so the user can review them in Sequenced Diff Review (`Cmd+Shift+D`).
   - Respect `KOVA_PROJECT_ROOT` and `KOVA_WORKTREE_ID`; never switch branches inside the base `main` worktree.
";

/// Installs the `kova-ide` skill (`SKILL.md`) into `~/.agents/skills/kova-ide/` and
/// `~/.claude/skills/kova-ide/`.
///
/// # Errors
///
/// Returns an error if `HOME` cannot be resolved or writing the skill file fails.
pub fn install_kova_skills() -> Result<String, String> {
    let home = home_dir()?;
    let report = install_kova_skills_in_home(&home)?;
    Ok(report.join("\n"))
}

fn install_kova_skills_in_home(home: &Path) -> Result<Vec<String>, String> {
    let targets = [
        home.join(".agents")
            .join("skills")
            .join("kova-ide")
            .join("SKILL.md"),
        home.join(".claude")
            .join("skills")
            .join("kova-ide")
            .join("SKILL.md"),
    ];
    let mut report = Vec::with_capacity(targets.len());
    for path in targets {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("Failed to create {}: {err}", parent.display()))?;
        }
        std::fs::write(&path, KOVA_IDE_SKILL_MD)
            .map_err(|err| format!("Failed to write {}: {err}", path.display()))?;
        report.push(format!("Installed kova-ide skill at {}", path.display()));
    }
    Ok(report)
}

/// Registers Kova's recommended agent hooks (`Notification`, `PreToolUse` auto-checkpoint, and
/// `Stop`) in Claude Code (`~/.claude/settings.json`), preserving all existing user hooks.
///
/// # Errors
///
/// Returns an error if `HOME` cannot be resolved or `~/.claude/settings.json` cannot be updated.
pub fn install_agent_hooks() -> Result<String, String> {
    let home = home_dir()?;
    let kova_bin = resolve_installed_or_current_kova(&home);
    install_agent_hooks_in_home(&home, &kova_bin)
}

fn install_agent_hooks_in_home(home: &Path, kova_bin: &Path) -> Result<String, String> {
    let settings_path = home.join(".claude").join("settings.json");
    if let Some(parent) = settings_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create {}: {err}", parent.display()))?;
    }
    let mut root: Value = if settings_path.is_file() {
        let text = std::fs::read_to_string(&settings_path)
            .map_err(|err| format!("Failed to read {}: {err}", settings_path.display()))?;
        if text.trim().is_empty() {
            Value::Object(Map::new())
        } else {
            serde_json::from_str(&text)
                .map_err(|err| format!("Invalid JSON in {}: {err}", settings_path.display()))?
        }
    } else {
        Value::Object(Map::new())
    };

    let obj = root.as_object_mut().ok_or_else(|| {
        format!(
            "Expected top-level JSON object in {}",
            settings_path.display()
        )
    })?;
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("Expected `hooks` object in {}", settings_path.display()))?;

    let kova = kova_bin.display().to_string();
    let notify_cmd = format!("\"{kova}\" notify \"Agent needs attention\" || true");
    let checkpoint_cmd =
        format!("\"{kova}\" checkpoint --debounce 60 --label \"Before agent edit\" || true");
    let stop_cmd = format!("\"{kova}\" notify \"Agent finished\" || true");

    upsert_claude_hook(hooks, "Notification", None, &notify_cmd)?;
    upsert_claude_hook(
        hooks,
        "PreToolUse",
        Some("Edit|Write|MultiEdit"),
        &checkpoint_cmd,
    )?;
    upsert_claude_hook(hooks, "Stop", None, &stop_cmd)?;

    let encoded = serde_json::to_string_pretty(&root)
        .map_err(|err| format!("Failed to serialize {}: {err}", settings_path.display()))?;
    std::fs::write(&settings_path, format!("{encoded}\n"))
        .map_err(|err| format!("Failed to write {}: {err}", settings_path.display()))?;
    Ok(format!(
        "Installed Kova hooks (Notification, PreToolUse checkpoint, Stop) in {}",
        settings_path.display()
    ))
}

fn upsert_claude_hook(
    hooks: &mut Map<String, Value>,
    event: &str,
    matcher: Option<&str>,
    command: &str,
) -> Result<(), String> {
    let entries = hooks
        .entry(event.to_owned())
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| format!("Expected array for hooks.{event}"))?;

    let already_present = entries.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(Value::as_array)
            .is_some_and(|list| {
                list.iter()
                    .any(|h| h.get("command").and_then(Value::as_str) == Some(command))
            })
    });
    if already_present {
        return Ok(());
    }

    let mut rule = Map::new();
    if let Some(m) = matcher {
        rule.insert("matcher".to_owned(), Value::String(m.to_owned()));
    }
    rule.insert(
        "hooks".to_owned(),
        json!([{
            "type": "command",
            "command": command
        }]),
    );
    entries.push(Value::Object(rule));
    Ok(())
}

/// Runs `kova checkpoint` (`--list`, `--restore`, or create with optional `--debounce`).
///
/// # Errors
///
/// Returns an error if the workspace root cannot be resolved or the checkpoint operation fails.
pub fn run_checkpoint_cli(
    label: Option<&str>,
    debounce_secs: Option<u64>,
    list: bool,
    restore: bool,
) -> Result<String, String> {
    let root = std::env::var_os("KOVA_PROJECT_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| "Failed to determine workspace root".to_owned())?;

    if list {
        let checkpoints = kova_tools::git::list_shadow_checkpoints(&root);
        if checkpoints.is_empty() {
            return Ok("No shadow checkpoints saved for this worktree.".to_owned());
        }
        let lines: Vec<String> = checkpoints
            .iter()
            .map(|cp| format!("{}  ({} files)  {}", cp.id, cp.file_count, cp.label))
            .collect();
        return Ok(lines.join("\n"));
    }

    if restore {
        let (cp, count) = kova_tools::git::restore_latest_shadow_checkpoint(&root)
            .map_err(|err| format!("Failed to restore checkpoint: {err}"))?;
        return Ok(format!(
            "Restored checkpoint '{}' ({count} files)",
            cp.label
        ));
    }

    if let Some(secs) = debounce_secs
        && let Some(latest) = kova_tools::git::list_shadow_checkpoints(&root).first()
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if now.saturating_sub(latest.created_at_secs) < secs {
            return Ok(format!(
                "Skipped checkpoint (debounced, latest: {})",
                latest.id
            ));
        }
    }

    let cp = kova_tools::git::create_shadow_checkpoint(&root, label.unwrap_or("CLI snapshot"))
        .map_err(|err| format!("Failed to create checkpoint: {err}"))?;
    Ok(format!(
        "Saved shadow checkpoint {} ({} files): {}",
        cp.id, cp.file_count, cp.label
    ))
}

fn resolve_installed_or_current_kova(home: &Path) -> PathBuf {
    let local_link = home.join(".local").join("bin").join("kova");
    if local_link.exists() {
        return local_link;
    }
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("kova"))
}

fn default_local_bin_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".local").join("bin"))
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is not set".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "kova_install_{label}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn register_mcp_clients_preserves_existing_servers_and_is_idempotent() {
        let home = unique_temp_dir("mcp_reg");
        let claude = home.join(".claude.json");
        std::fs::write(
            &claude,
            r#"{"theme":"dark","mcpServers":{"other":{"command":"other-mcp","args":[]}}}"#,
        )
        .unwrap();

        let fake_bin = Path::new("/usr/local/bin/kova");
        let report = register_mcp_clients_in_home(&home, fake_bin).expect("register");
        assert_eq!(report.len(), 3);

        // Verify Claude config kept existing keys and added kova.
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&claude).unwrap()).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["mcpServers"]["other"]["command"], "other-mcp");
        assert_eq!(
            parsed["mcpServers"]["kova"]["command"],
            "/usr/local/bin/kova"
        );
        assert_eq!(parsed["mcpServers"]["kova"]["args"][0], "mcp");

        // Re-running is idempotent for Codex TOML too.
        register_mcp_clients_in_home(&home, fake_bin).expect("second register");
        let codex_text = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert_eq!(codex_text.matches("[mcp_servers.kova]").count(), 1);

        drop(std::fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn install_cli_symlink_creates_and_replaces_symlink() {
        let dir = unique_temp_dir("cli_sym");
        let target_bin = dir.join("fake_kova_bin");
        std::fs::write(&target_bin, "#!/bin/sh\n").unwrap();
        let bin_dir = dir.join("bin");

        let msg = install_cli_symlink_at(&target_bin, &bin_dir).expect("install");
        assert!(msg.contains("kova"));
        assert_eq!(
            std::fs::read_link(bin_dir.join("kova")).unwrap(),
            target_bin
        );

        // Idempotent replacement.
        install_cli_symlink_at(&target_bin, &bin_dir).expect("reinstall");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn install_skills_and_hooks_are_idempotent_and_preserve_existing_config() {
        let home = unique_temp_dir("skills_hooks");
        let claude_dir = home.join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"model":"opus","hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo custom"}]}]}}"#,
        )
        .unwrap();

        let skill_report = install_kova_skills_in_home(&home).expect("install skills");
        assert_eq!(skill_report.len(), 2);
        assert!(home.join(".agents/skills/kova-ide/SKILL.md").is_file());
        assert!(home.join(".claude/skills/kova-ide/SKILL.md").is_file());

        let fake_bin = Path::new("/usr/local/bin/kova");
        install_agent_hooks_in_home(&home, fake_bin).expect("first hooks install");
        install_agent_hooks_in_home(&home, fake_bin).expect("second hooks install");

        let parsed: Value = serde_json::from_str(
            &std::fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["model"], "opus");
        assert_eq!(parsed["hooks"]["Notification"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        // Existing custom Stop hook + 1 Kova Stop hook (not duplicated on second install).
        assert_eq!(parsed["hooks"]["Stop"].as_array().unwrap().len(), 2);

        drop(std::fs::remove_dir_all(&home));
    }
}
