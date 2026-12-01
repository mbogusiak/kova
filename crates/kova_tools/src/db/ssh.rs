//! `OpenSSH` bastion tunnel management (`ssh -N -T -L ...`) with `SSH_ASKPASS` support.
//!
//! Avoids C-library dependencies (`libssh2-sys` / `cmake`) by spawning the system
//! `ssh` binary and passing any password or key passphrase via an `SSH_ASKPASS`
//! helper script reading an environment variable on the child process — never via
//! command-line arguments (`argv`).

use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use kova_config::{ConnectionProfile, SshAuthMethod, SshTunnelConfig};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use zeroize::Zeroizing;

use crate::db::error::DbError;
use crate::db::model::QueryCancelHandle;
use crate::db::secrets::ConnectionSecrets;

/// Active `OpenSSH` local port-forwarding tunnel.
///
/// Automatically terminates the child `ssh` process and cleans up any temporary
/// `SSH_ASKPASS` directory when dropped.
#[derive(Debug)]
pub struct SshTunnelGuard {
    local_port: u16,
    child: Child,
    _askpass_dir: Option<TempDir>,
}

impl SshTunnelGuard {
    /// Returns the local loopback port forwarding to the remote database server.
    #[must_use]
    pub const fn local_port(&self) -> u16 {
        self.local_port
    }

    /// Returns `("127.0.0.1", local_port)` for driver TCP connections.
    #[must_use]
    pub fn local_endpoint(&self) -> (String, u16) {
        ("127.0.0.1".to_owned(), self.local_port)
    }

    /// Opens an `OpenSSH` port-forwarding tunnel for `profile` and waits until the
    /// local forwarded socket accepts TCP connections.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Validation`] if the profile lacks a remote host/port,
    /// [`DbError::AuthFailed`] if password auth is requested without a password,
    /// [`DbError::Cancelled`] if cancelled via `cancel`, [`DbError::Timeout`] on
    /// timeout, or [`DbError::SshTunnelFailed`] if `ssh` fails to start or forward.
    pub async fn start(
        profile: &ConnectionProfile,
        secrets: &ConnectionSecrets,
        cancel: &QueryCancelHandle,
    ) -> Result<Self, DbError> {
        let remote_host = profile
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .ok_or_else(|| {
                DbError::Validation("SSH tunnel requires a non-empty database host".to_owned())
            })?;
        let remote_port = profile.effective_port().ok_or_else(|| {
            DbError::Validation("SSH tunnel requires a target database port".to_owned())
        })?;

        let local_port = allocate_ephemeral_port()?;
        let spec =
            build_ssh_command_spec(&profile.ssh, local_port, remote_host, remote_port, secrets)?;

        let (askpass_dir, askpass_env) =
            prepare_askpass_helper(spec.askpass_secret.as_deref().map(String::as_str))?;

        let mut cmd = Command::new("ssh");
        cmd.args(&spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        for (k, v) in &askpass_env {
            cmd.env(k, v.as_str());
        }

        let mut child = cmd.spawn().map_err(|err| {
            DbError::SshTunnelFailed(format!("failed to launch `ssh` binary: {err}"))
        })?;

        let timeout = Duration::from_secs(profile.pool.connect_timeout_secs.max(1));
        wait_for_forwarded_port(&mut child, local_port, timeout, cancel).await?;

        Ok(Self {
            local_port,
            child,
            _askpass_dir: askpass_dir,
        })
    }

    /// Gracefully terminates the child `ssh` process.
    pub async fn close(mut self) {
        drop(self.child.start_kill());
        drop(tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await);
    }
}

impl Drop for SshTunnelGuard {
    fn drop(&mut self) {
        drop(self.child.start_kill());
    }
}

/// Pure specification of the `ssh` invocation (inspected by unit tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshCommandSpec {
    pub(crate) args: Vec<String>,
    pub(crate) env: HashMap<String, String>,
    pub(crate) askpass_secret: Option<Zeroizing<String>>,
}

pub(crate) fn build_ssh_command_spec(
    ssh: &SshTunnelConfig,
    local_port: u16,
    remote_host: &str,
    remote_port: u16,
    secrets: &ConnectionSecrets,
) -> Result<SshCommandSpec, DbError> {
    if !ssh.enabled {
        return Err(DbError::Validation(
            "cannot start SSH tunnel when `ssh.enabled` is false".to_owned(),
        ));
    }
    if ssh.host.trim().is_empty() || ssh.username.trim().is_empty() {
        return Err(DbError::Validation(
            "SSH tunnel requires non-empty host and username".to_owned(),
        ));
    }

    let mut args = vec![
        "-N".to_owned(),
        "-T".to_owned(),
        "-o".to_owned(),
        "ExitOnForwardFailure=yes".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=30".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "StrictHostKeyChecking=accept-new".to_owned(),
        "-p".to_owned(),
        ssh.port.to_string(),
        "-L".to_owned(),
        format!("127.0.0.1:{local_port}:{remote_host}:{remote_port}"),
    ];

    let mut env = HashMap::new();
    let mut askpass_secret = None;

    match ssh.auth_method {
        SshAuthMethod::Agent => {
            args.push("-o".to_owned());
            args.push("BatchMode=yes".to_owned());
        }
        SshAuthMethod::KeyPair => {
            if let Some(key_path) = ssh.private_key_path.as_deref() {
                args.push("-i".to_owned());
                args.push(key_path.to_string_lossy().into_owned());
                args.push("-o".to_owned());
                args.push("IdentitiesOnly=yes".to_owned());
            }
            if let Some(passphrase) = secrets.ssh_passphrase.as_ref() {
                askpass_secret = Some(passphrase.clone());
                env.insert("SSH_ASKPASS_REQUIRE".to_owned(), "force".to_owned());
                env.insert("DISPLAY".to_owned(), "kova:0".to_owned());
            } else {
                args.push("-o".to_owned());
                args.push("BatchMode=yes".to_owned());
            }
        }
        SshAuthMethod::Password => {
            let password = secrets.ssh_password.as_ref().ok_or_else(|| {
                DbError::AuthFailed(
                    "SSH password authentication requires an SSH password".to_owned(),
                )
            })?;
            askpass_secret = Some(password.clone());
            args.push("-o".to_owned());
            args.push("PreferredAuthentications=password,keyboard-interactive".to_owned());
            args.push("-o".to_owned());
            args.push("PubkeyAuthentication=no".to_owned());
            env.insert("SSH_ASKPASS_REQUIRE".to_owned(), "force".to_owned());
            env.insert("DISPLAY".to_owned(), "kova:0".to_owned());
        }
    }

    args.push(format!("{}@{}", ssh.username.trim(), ssh.host.trim()));

    Ok(SshCommandSpec {
        args,
        env,
        askpass_secret,
    })
}

fn allocate_ephemeral_port() -> Result<u16, DbError> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|err| {
        DbError::SshTunnelFailed(format!("failed to bind ephemeral loopback port: {err}"))
    })?;
    let port = listener
        .local_addr()
        .map_err(|err| {
            DbError::SshTunnelFailed(format!("failed to inspect local tunnel port: {err}"))
        })?
        .port();
    drop(listener);
    Ok(port)
}

type AskpassHelperEnv = (Option<TempDir>, Vec<(&'static str, Zeroizing<String>)>);

fn prepare_askpass_helper(secret: Option<&str>) -> Result<AskpassHelperEnv, DbError> {
    let Some(secret) = secret else {
        return Ok((None, Vec::new()));
    };

    let dir = TempDir::new().map_err(|err| {
        DbError::SshTunnelFailed(format!("failed creating temporary SSH_ASKPASS dir: {err}"))
    })?;
    let script_path: PathBuf = dir.path().join("askpass.sh");
    // Read secret from child env var so neither argv nor the temp script contains plaintext secrets.
    let script = "#!/bin/sh\nprintf '%s\\n' \"$KOVA_SSH_ASKPASS_SECRET\"\n";
    fs::write(&script_path, script).map_err(|err| {
        DbError::SshTunnelFailed(format!("failed writing SSH_ASKPASS script: {err}"))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).map_err(|err| {
            DbError::SshTunnelFailed(format!("failed setting 0700 on SSH_ASKPASS script: {err}"))
        })?;
    }

    let env_vars = vec![
        (
            "SSH_ASKPASS",
            Zeroizing::new(script_path.to_string_lossy().into_owned()),
        ),
        ("KOVA_SSH_ASKPASS_SECRET", Zeroizing::new(secret.to_owned())),
    ];

    Ok((Some(dir), env_vars))
}

async fn wait_for_forwarded_port(
    child: &mut Child,
    local_port: u16,
    timeout: Duration,
    cancel: &QueryCancelHandle,
) -> Result<(), DbError> {
    let deadline = Instant::now() + timeout;
    let mut cancel_rx = cancel.subscribe();

    loop {
        if *cancel_rx.borrow() {
            drop(child.start_kill());
            return Err(DbError::Cancelled);
        }

        if let Some(status) = child.try_wait().map_err(|err| {
            DbError::SshTunnelFailed(format!("failed checking ssh process status: {err}"))
        })? {
            let stderr = read_child_stderr(child).await;
            let detail = if stderr.is_empty() {
                format!("ssh exited prematurely with status {status}")
            } else {
                format!("ssh exited ({status}): {stderr}")
            };
            return Err(DbError::SshTunnelFailed(detail));
        }

        if TcpStream::connect(("127.0.0.1", local_port)).await.is_ok() {
            return Ok(());
        }

        let now = Instant::now();
        if now >= deadline {
            drop(child.start_kill());
            return Err(DbError::Timeout(format!(
                "SSH tunnel to local port {local_port} timed out after {}s",
                timeout.as_secs()
            )));
        }

        let remaining = deadline.saturating_duration_since(now);
        let sleep_dur = remaining.min(Duration::from_millis(25));

        tokio::select! {
            changed = cancel_rx.changed() => {
                if changed.is_ok() && *cancel_rx.borrow() {
                    drop(child.start_kill());
                    return Err(DbError::Cancelled);
                }
            }
            () = tokio::time::sleep(sleep_dur) => {}
        }
    }
}

async fn read_child_stderr(child: &mut Child) -> String {
    use tokio::io::AsyncReadExt as _;
    let Some(mut stderr) = child.stderr.take() else {
        return String::new();
    };
    let mut buf = Vec::new();
    drop(tokio::time::timeout(Duration::from_millis(200), stderr.read_to_end(&mut buf)).await);
    String::from_utf8_lossy(&buf).trim().to_owned()
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use std::path::PathBuf;

    use kova_config::{SshAuthMethod, SshTunnelConfig};
    use zeroize::Zeroizing;

    use super::build_ssh_command_spec;
    use crate::db::error::DbError;
    use crate::db::secrets::ConnectionSecrets;

    #[test]
    fn ssh_command_builds_safe_args_without_secrets_in_argv() {
        let cfg = SshTunnelConfig {
            enabled: true,
            host: "bastion.example.com".to_owned(),
            port: 2222,
            username: "deploy".to_owned(),
            auth_method: SshAuthMethod::Password,
            private_key_path: None,
        };
        let secrets = ConnectionSecrets {
            db_password: None,
            ssh_password: Some(Zeroizing::new("ultra-secret-ssh-pw".to_owned())),
            ssh_passphrase: None,
        };

        let spec = build_ssh_command_spec(&cfg, 54321, "10.0.0.12", 5432, &secrets)
            .expect("valid ssh spec");

        assert!(
            spec.args
                .contains(&"127.0.0.1:54321:10.0.0.12:5432".to_owned())
        );
        assert!(spec.args.contains(&"ExitOnForwardFailure=yes".to_owned()));
        assert!(spec.args.contains(&"deploy@bastion.example.com".to_owned()));
        assert!(!spec.args.iter().any(|a| a.contains("ultra-secret-ssh-pw")));
        assert!(!spec.args.iter().any(|a| a == "BatchMode=yes"));
        assert_eq!(
            spec.env.get("SSH_ASKPASS_REQUIRE").map(String::as_str),
            Some("force")
        );
        assert_eq!(spec.env.get("DISPLAY").map(String::as_str), Some("kova:0"));
        assert_eq!(
            spec.askpass_secret.as_deref().map(String::as_str),
            Some("ultra-secret-ssh-pw")
        );
    }

    #[test]
    fn ssh_password_auth_requires_password_and_keypair_uses_identity_file() {
        let pw_cfg = SshTunnelConfig {
            enabled: true,
            host: "bastion.example.com".to_owned(),
            port: 22,
            username: "ops".to_owned(),
            auth_method: SshAuthMethod::Password,
            private_key_path: None,
        };
        let err = build_ssh_command_spec(
            &pw_cfg,
            40000,
            "db.internal",
            5432,
            &ConnectionSecrets::default(),
        )
        .expect_err("missing ssh password must fail");
        assert!(matches!(err, DbError::AuthFailed(_)));

        let key_cfg = SshTunnelConfig {
            enabled: true,
            host: "bastion.example.com".to_owned(),
            port: 22,
            username: "ops".to_owned(),
            auth_method: SshAuthMethod::KeyPair,
            private_key_path: Some(PathBuf::from("/home/ops/.ssh/id_ed25519")),
        };
        let spec = build_ssh_command_spec(
            &key_cfg,
            40001,
            "db.internal",
            3306,
            &ConnectionSecrets::default(),
        )
        .expect("keypair without passphrase uses batch mode");
        assert!(spec.args.contains(&"/home/ops/.ssh/id_ed25519".to_owned()));
        assert!(spec.args.contains(&"IdentitiesOnly=yes".to_owned()));
        assert!(spec.args.contains(&"BatchMode=yes".to_owned()));
        assert!(spec.askpass_secret.is_none());
    }
}
