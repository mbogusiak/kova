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
}
