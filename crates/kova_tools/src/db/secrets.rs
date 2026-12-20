//! Secure in-memory and OS keychain storage for database and SSH secrets.
//!
//! Secrets are wrapped in [`zeroize::Zeroizing`], redacted in `Debug` output,
//! and passed to OS keychain tools (`security -i` on macOS, `secret-tool` on Linux)
//! strictly over `stdin` so passwords never appear in process `argv`.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use kova_config::{ConnectionProfile, PasswordStorage};
use zeroize::Zeroizing;

use crate::db::error::DbError;

/// Keychain service identifier shared by macOS Keychain and Linux Secret Service.
pub const KEYCHAIN_SERVICE_NAME: &str = "com.kova.ide.database";

/// Identifies which secret slot belongs to a [`ConnectionProfile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretKind {
    /// Primary database login password.
    DbPassword,
    /// Password used for [`kova_config::SshAuthMethod::Password`].
    SshPassword,
    /// Passphrase unlocking [`kova_config::SshAuthMethod::KeyPair`].
    SshPassphrase,
}

impl SecretKind {
    /// Canonical lowercase identifier used in keychain account/attribute tags.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DbPassword => "db_password",
            Self::SshPassword => "ssh_password",
            Self::SshPassphrase => "ssh_passphrase",
        }
    }

    /// All secret slots associated with a profile.
    pub const ALL: [Self; 3] = [Self::DbPassword, Self::SshPassword, Self::SshPassphrase];
}

/// Sensitive credentials required to open a database connection and optional SSH tunnel.
///
/// Implements a custom [`fmt::Debug`] that always emits `"[REDACTED]"` for populated secrets.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ConnectionSecrets {
    /// Database user password.
    pub db_password: Option<Zeroizing<String>>,
    /// SSH bastion password.
    pub ssh_password: Option<Zeroizing<String>>,
    /// Passphrase for an encrypted SSH private key.
    pub ssh_passphrase: Option<Zeroizing<String>>,
}

impl fmt::Debug for ConnectionSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionSecrets")
            .field(
                "db_password",
                &self.db_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "ssh_password",
                &self.ssh_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "ssh_passphrase",
                &self.ssh_passphrase.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl ConnectionSecrets {
    /// Constructs [`ConnectionSecrets`] from optional plain strings, wrapping any non-empty
    /// values in [`Zeroizing`] and treating empty strings as absent.
    #[must_use]
    pub fn from_plain(
        db_password: Option<String>,
        ssh_password: Option<String>,
        ssh_passphrase: Option<String>,
    ) -> Self {
        Self {
            db_password: db_password.filter(|s| !s.is_empty()).map(Zeroizing::new),
            ssh_password: ssh_password.filter(|s| !s.is_empty()).map(Zeroizing::new),
            ssh_passphrase: ssh_passphrase.filter(|s| !s.is_empty()).map(Zeroizing::new),
        }
    }

    /// Returns `true` when no secret fields are populated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.db_password.is_none() && self.ssh_password.is_none() && self.ssh_passphrase.is_none()
    }

    /// Returns the secret corresponding to `kind`, if set.
    #[must_use]
    pub fn get_kind(&self, kind: SecretKind) -> Option<&Zeroizing<String>> {
        match kind {
            SecretKind::DbPassword => self.db_password.as_ref(),
            SecretKind::SshPassword => self.ssh_password.as_ref(),
            SecretKind::SshPassphrase => self.ssh_passphrase.as_ref(),
        }
    }

    /// Sets the secret slot identified by `kind`.
    pub fn set_kind(&mut self, kind: SecretKind, value: Option<Zeroizing<String>>) {
        match kind {
            SecretKind::DbPassword => self.db_password = value,
            SecretKind::SshPassword => self.ssh_password = value,
            SecretKind::SshPassphrase => self.ssh_passphrase = value,
        }
    }

    /// Returns a merged copy where missing slots fall back to `fallback`.
    #[must_use]
    pub fn merged_with(&self, fallback: &Self) -> Self {
        Self {
            db_password: self
                .db_password
                .clone()
                .or_else(|| fallback.db_password.clone()),
            ssh_password: self
                .ssh_password
                .clone()
                .or_else(|| fallback.ssh_password.clone()),
            ssh_passphrase: self
                .ssh_passphrase
                .clone()
                .or_else(|| fallback.ssh_passphrase.clone()),
        }
    }
}

/// Boxed future returned by [`SecretStore`] methods.
pub type SecretFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DbError>> + Send + 'a>>;

/// Asynchronous interface for storing and retrieving connection secrets.
pub trait SecretStore: Send + Sync {
    /// Retrieves a stored secret for `(profile_id, kind)`, or `None` if absent.
    fn get<'a>(
        &'a self,
        profile_id: &'a str,
        kind: SecretKind,
    ) -> SecretFuture<'a, Option<Zeroizing<String>>>;

    /// Stores or updates a secret for `(profile_id, kind)`.
    fn set<'a>(
        &'a self,
        profile_id: &'a str,
        kind: SecretKind,
        secret: Zeroizing<String>,
    ) -> SecretFuture<'a, ()>;

    /// Deletes a stored secret for `(profile_id, kind)` if present.
    fn delete<'a>(&'a self, profile_id: &'a str, kind: SecretKind) -> SecretFuture<'a, ()>;
}

/// Loads all secret slots for `profile_id` from `store`.
///
/// # Errors
///
/// Propagates [`DbError::SecretStoreUnavailable`] or [`DbError::Validation`] if reading fails.
pub async fn load_profile_secrets(
    store: &dyn SecretStore,
    profile_id: &str,
) -> Result<ConnectionSecrets, DbError> {
    let mut secrets = ConnectionSecrets::default();
    for kind in SecretKind::ALL {
        let val = store.get(profile_id, kind).await?;
        secrets.set_kind(kind, val);
    }
    Ok(secrets)
}

/// Saves non-empty secret slots from `secrets` and deletes cleared slots in `store`.
///
/// # Errors
///
/// Propagates [`DbError`] from the underlying store.
pub async fn save_profile_secrets(
    store: &dyn SecretStore,
    profile_id: &str,
    secrets: &ConnectionSecrets,
) -> Result<(), DbError> {
    for kind in SecretKind::ALL {
        match secrets.get_kind(kind) {
            Some(secret) => store.set(profile_id, kind, secret.clone()).await?,
            None => store.delete(profile_id, kind).await?,
        }
    }
    Ok(())
}

/// Deletes all secret slots for `profile_id` from `store`.
///
/// # Errors
///
/// Propagates [`DbError`] from the underlying store.
pub async fn delete_profile_secrets(
    store: &dyn SecretStore,
    profile_id: &str,
) -> Result<(), DbError> {
    for kind in SecretKind::ALL {
        store.delete(profile_id, kind).await?;
    }
    Ok(())
}

/// Resolves credentials for `profile` according to [`PasswordStorage`] policy,
/// using `explicit_secrets` when supplied or falling back to `session_store` / `keychain_store`.
///
/// # Errors
///
/// Propagates store read errors.
pub async fn resolve_profile_secrets(
    profile: &ConnectionProfile,
    explicit_secrets: Option<&ConnectionSecrets>,
    session_store: &InMemorySecretStore,
    keychain_store: &dyn SecretStore,
) -> Result<ConnectionSecrets, DbError> {
    let stored = match profile.password_storage {
        PasswordStorage::Keychain => load_profile_secrets(keychain_store, &profile.id).await?,
        PasswordStorage::SessionOnly => load_profile_secrets(session_store, &profile.id).await?,
        PasswordStorage::Prompt => ConnectionSecrets::default(),
    };
    Ok(explicit_secrets.map_or(stored.clone(), |override_secrets| {
        override_secrets.merged_with(&stored)
    }))
}

type SecretMap = HashMap<(String, SecretKind), Zeroizing<String>>;

/// Ephemeral in-memory secret store used for `PasswordStorage::SessionOnly` and headless tests.
#[derive(Clone, Default)]
pub struct InMemorySecretStore {
    entries: Arc<RwLock<SecretMap>>,
}

impl fmt::Debug for InMemorySecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.read().map_or(0, |guard| guard.len());
        f.debug_struct("InMemorySecretStore")
            .field("entry_count", &count)
            .finish()
    }
}

impl InMemorySecretStore {
    /// Creates an empty in-memory secret store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for InMemorySecretStore {
    fn get<'a>(
        &'a self,
        profile_id: &'a str,
        kind: SecretKind,
    ) -> SecretFuture<'a, Option<Zeroizing<String>>> {
        Box::pin(async move {
            validate_secret_profile_id(profile_id)?;
            let guard = self
                .entries
                .read()
                .map_err(|err| DbError::SecretStoreUnavailable(format!("lock poisoned: {err}")))?;
            Ok(guard.get(&(profile_id.to_owned(), kind)).cloned())
        })
    }

    fn set<'a>(
        &'a self,
        profile_id: &'a str,
        kind: SecretKind,
        secret: Zeroizing<String>,
    ) -> SecretFuture<'a, ()> {
        Box::pin(async move {
            validate_secret_profile_id(profile_id)?;
            let mut guard = self
                .entries
                .write()
                .map_err(|err| DbError::SecretStoreUnavailable(format!("lock poisoned: {err}")))?;
            guard.insert((profile_id.to_owned(), kind), secret);
            Ok(())
        })
    }

    fn delete<'a>(&'a self, profile_id: &'a str, kind: SecretKind) -> SecretFuture<'a, ()> {
        Box::pin(async move {
            validate_secret_profile_id(profile_id)?;
            let mut guard = self
                .entries
                .write()
                .map_err(|err| DbError::SecretStoreUnavailable(format!("lock poisoned: {err}")))?;
            guard.remove(&(profile_id.to_owned(), kind));
            Ok(())
        })
    }
}

/// macOS Keychain secret store backed by `/usr/bin/security`.
///
/// Writes pass commands through `security -i` over `stdin` with hexadecimal `-X` encoding
/// so secrets never appear in process `argv` and arbitrary characters/newlines are preserved.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Default)]
pub struct MacOsKeychainStore {
    service: String,
}

#[cfg(target_os = "macos")]
impl MacOsKeychainStore {
    /// Creates a store targeting [`KEYCHAIN_SERVICE_NAME`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            service: KEYCHAIN_SERVICE_NAME.to_owned(),
        }
    }
}

#[cfg(target_os = "macos")]
impl SecretStore for MacOsKeychainStore {
    fn get<'a>(
        &'a self,
        profile_id: &'a str,
        kind: SecretKind,
    ) -> SecretFuture<'a, Option<Zeroizing<String>>> {
        Box::pin(async move {
            validate_secret_profile_id(profile_id)?;
            let account = keychain_account(profile_id, kind);
            let args = build_macos_lookup_args(&self.service, &account);
            let output = run_secret_command("/usr/bin/security", &args, None).await?;
            if output.status.success() {
                let raw = String::from_utf8(output.stdout).map_err(|err| {
                    DbError::SecretStoreUnavailable(format!(
                        "macOS Keychain returned non-UTF-8 secret: {err}"
                    ))
                })?;
                let trimmed = raw.strip_suffix('\n').unwrap_or(&raw);
                let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
                return Ok(Some(Zeroizing::new(trimmed.to_owned())));
            }
            // Exit status 44 is errSecItemNotFound in /usr/bin/security.
            if output.status.code() == Some(44) {
                return Ok(None);
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("could not be found") {
                return Ok(None);
            }
            Err(DbError::SecretStoreUnavailable(format!(
                "macOS Keychain lookup failed (status {:?}): {}",
                output.status.code(),
                stderr.trim()
            )))
        })
    }

    fn set<'a>(
        &'a self,
        profile_id: &'a str,
        kind: SecretKind,
        secret: Zeroizing<String>,
    ) -> SecretFuture<'a, ()> {
        Box::pin(async move {
            validate_secret_profile_id(profile_id)?;
            let account = keychain_account(profile_id, kind);
            let stdin_script = build_macos_interactive_add_stdin(&self.service, &account, &secret);
            let args = build_macos_interactive_argv();
            let output =
                run_secret_command("/usr/bin/security", &args, Some(&stdin_script)).await?;
            if output.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(DbError::SecretStoreUnavailable(format!(
                "macOS Keychain store failed (status {:?}): {}",
                output.status.code(),
                stderr.trim()
            )))
        })
    }

    fn delete<'a>(&'a self, profile_id: &'a str, kind: SecretKind) -> SecretFuture<'a, ()> {
        Box::pin(async move {
            validate_secret_profile_id(profile_id)?;
            let account = keychain_account(profile_id, kind);
            let args = build_macos_delete_args(&self.service, &account);
            let output = run_secret_command("/usr/bin/security", &args, None).await?;
            if output.status.success() || output.status.code() == Some(44) {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("could not be found") {
                return Ok(());
            }
            Err(DbError::SecretStoreUnavailable(format!(
                "macOS Keychain delete failed (status {:?}): {}",
                output.status.code(),
                stderr.trim()
            )))
        })
    }
}

/// Linux Secret Service (`libsecret`) store backed by `secret-tool`.
///
/// Secrets passed to `secret-tool store` are streamed over `stdin` so they are
/// never exposed in process `argv`.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Default)]
pub struct LinuxSecretServiceStore {
    service: String,
}

#[cfg(target_os = "linux")]
impl LinuxSecretServiceStore {
    /// Creates a store targeting [`KEYCHAIN_SERVICE_NAME`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            service: KEYCHAIN_SERVICE_NAME.to_owned(),
        }
    }
}

#[cfg(target_os = "linux")]
impl SecretStore for LinuxSecretServiceStore {
    fn get<'a>(
        &'a self,
        profile_id: &'a str,
        kind: SecretKind,
    ) -> SecretFuture<'a, Option<Zeroizing<String>>> {
        Box::pin(async move {
            validate_secret_profile_id(profile_id)?;
            let args = build_linux_lookup_args(&self.service, profile_id, kind);
            let output = run_secret_command("secret-tool", &args, None).await?;
            if output.status.success() {
                let raw = String::from_utf8(output.stdout).map_err(|err| {
                    DbError::SecretStoreUnavailable(format!(
                        "secret-tool returned non-UTF-8 secret: {err}"
                    ))
                })?;
                return Ok(Some(Zeroizing::new(raw)));
            }
            if output.status.code() == Some(1) && output.stderr.is_empty() {
                return Ok(None);
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.trim().is_empty() {
                return Ok(None);
            }
            Err(DbError::SecretStoreUnavailable(format!(
                "secret-tool lookup failed (status {:?}): {}",
                output.status.code(),
                stderr.trim()
            )))
        })
    }

    fn set<'a>(
        &'a self,
        profile_id: &'a str,
        kind: SecretKind,
        secret: Zeroizing<String>,
    ) -> SecretFuture<'a, ()> {
        Box::pin(async move {
            validate_secret_profile_id(profile_id)?;
            let args = build_linux_store_args(&self.service, profile_id, kind);
            let output = run_secret_command("secret-tool", &args, Some(&secret)).await?;
            if output.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(DbError::SecretStoreUnavailable(format!(
                "secret-tool store failed (status {:?}): {}",
                output.status.code(),
                stderr.trim()
            )))
        })
    }

    fn delete<'a>(&'a self, profile_id: &'a str, kind: SecretKind) -> SecretFuture<'a, ()> {
        Box::pin(async move {
            validate_secret_profile_id(profile_id)?;
            let args = build_linux_clear_args(&self.service, profile_id, kind);
            let output = run_secret_command("secret-tool", &args, None).await?;
            if output.status.success() || output.status.code() == Some(1) {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(DbError::SecretStoreUnavailable(format!(
                "secret-tool clear failed (status {:?}): {}",
                output.status.code(),
                stderr.trim()
            )))
        })
    }
}

/// Returns the platform-default OS keychain store (macOS Keychain, Linux Secret Service,
/// or an in-memory fallback on other targets).
#[must_use]
pub fn default_secret_store() -> Arc<dyn SecretStore> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacOsKeychainStore::new())
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(LinuxSecretServiceStore::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Arc::new(InMemorySecretStore::new())
    }
}

fn validate_secret_profile_id(profile_id: &str) -> Result<(), DbError> {
    if profile_id.is_empty()
        || profile_id.contains(['\0', '\n', '\r', '"'])
        || profile_id.chars().any(char::is_whitespace)
    {
        return Err(DbError::Validation(format!(
            "invalid profile id for secret store: `{profile_id}`"
        )));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn keychain_account(profile_id: &str, kind: SecretKind) -> String {
    format!("{profile_id}:{}", kind.as_str())
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn build_macos_interactive_argv() -> Vec<String> {
    vec!["-i".to_owned()]
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn build_macos_interactive_add_stdin(
    service: &str,
    account: &str,
    secret: &str,
) -> Zeroizing<String> {
    let hex = encode_hex(secret.as_bytes());
    Zeroizing::new(format!(
        "add-generic-password -U -a \"{account}\" -s \"{service}\" -X {hex}\n"
    ))
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn build_macos_lookup_args(service: &str, account: &str) -> Vec<String> {
    vec![
        "find-generic-password".to_owned(),
        "-s".to_owned(),
        service.to_owned(),
        "-a".to_owned(),
        account.to_owned(),
        "-w".to_owned(),
    ]
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn build_macos_delete_args(service: &str, account: &str) -> Vec<String> {
    vec![
        "delete-generic-password".to_owned(),
        "-s".to_owned(),
        service.to_owned(),
        "-a".to_owned(),
        account.to_owned(),
    ]
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn build_linux_store_args(
    service: &str,
    profile_id: &str,
    kind: SecretKind,
) -> Vec<String> {
    vec![
        "store".to_owned(),
        format!("--label=Kova Database ({profile_id}:{})", kind.as_str()),
        "service".to_owned(),
        service.to_owned(),
        "profile".to_owned(),
        profile_id.to_owned(),
        "kind".to_owned(),
        kind.as_str().to_owned(),
    ]
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn build_linux_lookup_args(
    service: &str,
    profile_id: &str,
    kind: SecretKind,
) -> Vec<String> {
    vec![
        "lookup".to_owned(),
        "service".to_owned(),
        service.to_owned(),
        "profile".to_owned(),
        profile_id.to_owned(),
        "kind".to_owned(),
        kind.as_str().to_owned(),
    ]
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn build_linux_clear_args(
    service: &str,
    profile_id: &str,
    kind: SecretKind,
) -> Vec<String> {
    vec![
        "clear".to_owned(),
        "service".to_owned(),
        service.to_owned(),
        "profile".to_owned(),
        profile_id.to_owned(),
        "kind".to_owned(),
        kind.as_str().to_owned(),
    ]
}

#[cfg(any(target_os = "macos", test))]
fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn run_secret_command(
    program: &str,
    args: &[String],
    stdin_payload: Option<&str>,
) -> Result<std::process::Output, DbError> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;
    use tokio::process::Command;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });

    let mut child = cmd.spawn().map_err(|err| {
        DbError::SecretStoreUnavailable(format!("failed to invoke `{program}`: {err}"))
    })?;

    if let Some(payload) = stdin_payload
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(payload.as_bytes()).await.map_err(|err| {
            DbError::SecretStoreUnavailable(format!("failed writing stdin to `{program}`: {err}"))
        })?;
        stdin.shutdown().await.map_err(|err| {
            DbError::SecretStoreUnavailable(format!("failed closing stdin for `{program}`: {err}"))
        })?;
    }

    child.wait_with_output().await.map_err(|err| {
        DbError::SecretStoreUnavailable(format!("failed waiting for `{program}`: {err}"))
    })
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use zeroize::Zeroizing;

    use super::{
        ConnectionSecrets, InMemorySecretStore, KEYCHAIN_SERVICE_NAME, SecretKind,
        SecretStore as _, build_linux_clear_args, build_linux_lookup_args, build_linux_store_args,
        build_macos_delete_args, build_macos_interactive_add_stdin, build_macos_interactive_argv,
        build_macos_lookup_args, delete_profile_secrets, keychain_account, load_profile_secrets,
        save_profile_secrets,
    };

    #[test]
    fn connection_secrets_debug_always_redacts_secrets() {
        let secrets = ConnectionSecrets {
            db_password: Some(Zeroizing::new("super-secret-db-pass".to_owned())),
            ssh_password: Some(Zeroizing::new("ssh-secret".to_owned())),
            ssh_passphrase: Some(Zeroizing::new("key-passphrase".to_owned())),
        };
        let rendered = format!("{secrets:?}");
        assert!(!rendered.contains("super-secret-db-pass"));
        assert!(!rendered.contains("ssh-secret"));
        assert!(!rendered.contains("key-passphrase"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn in_memory_secret_store_crud_and_bulk_helpers() {
        let store = InMemorySecretStore::new();
        assert_eq!(
            store
                .get("pg-dev", SecretKind::DbPassword)
                .await
                .expect("get empty"),
            None
        );

        let initial = ConnectionSecrets {
            db_password: Some(Zeroizing::new("pw1".to_owned())),
            ssh_password: None,
            ssh_passphrase: Some(Zeroizing::new("pp1".to_owned())),
        };
        save_profile_secrets(&store, "pg-dev", &initial)
            .await
            .expect("save secrets");

        let loaded = load_profile_secrets(&store, "pg-dev")
            .await
            .expect("load secrets");
        assert_eq!(
            loaded.db_password.as_deref().map(String::as_str),
            Some("pw1")
        );
        assert_eq!(loaded.ssh_password, None);
        assert_eq!(
            loaded.ssh_passphrase.as_deref().map(String::as_str),
            Some("pp1")
        );

        delete_profile_secrets(&store, "pg-dev")
            .await
            .expect("delete secrets");
        let after_delete = load_profile_secrets(&store, "pg-dev")
            .await
            .expect("load empty");
        assert!(after_delete.is_empty());
    }

    #[test]
    fn macos_and_linux_keychain_commands_never_put_secrets_in_argv() {
        let secret = "p@ss\"with spaces\nand'quotes";
        let account = keychain_account("prod-pg", SecretKind::DbPassword);

        let mac_argv = build_macos_interactive_argv();
        assert_eq!(mac_argv, vec!["-i"]);
        assert!(!mac_argv.iter().any(|a| a.contains(secret)));

        let mac_stdin = build_macos_interactive_add_stdin(KEYCHAIN_SERVICE_NAME, &account, secret);
        assert!(mac_stdin.starts_with("add-generic-password -U "));
        assert!(mac_stdin.contains(" -X "));
        assert!(!mac_stdin.contains(secret));

        let lookup_args = build_macos_lookup_args(KEYCHAIN_SERVICE_NAME, &account);
        assert_eq!(lookup_args[0], "find-generic-password");
        let delete_args = build_macos_delete_args(KEYCHAIN_SERVICE_NAME, &account);
        assert_eq!(delete_args[0], "delete-generic-password");

        let linux_store =
            build_linux_store_args(KEYCHAIN_SERVICE_NAME, "prod-pg", SecretKind::SshPassphrase);
        assert_eq!(linux_store[0], "store");
        assert!(!linux_store.iter().any(|a| a.contains(secret)));
        assert_eq!(
            build_linux_lookup_args(KEYCHAIN_SERVICE_NAME, "prod-pg", SecretKind::DbPassword)[0],
            "lookup"
        );
        assert_eq!(
            build_linux_clear_args(KEYCHAIN_SERVICE_NAME, "prod-pg", SecretKind::DbPassword)[0],
            "clear"
        );
    }
}
