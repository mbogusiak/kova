//! Secret-reference-only policy for Kova configuration and project files (`KOVA-114`).
//!
//! Ensures plaintext secrets (passwords, API keys, tokens, private keys, or URL credentials)
//! are never accepted or persisted in `config.toml`, `settings.toml`, or `kova.toml`.
//! Only explicit OS Keychain (`keychain:...`) or environment-variable (`$VAR`, `${VAR}`,
//! `env:VAR`) references are permitted for secret-bearing keys.

use toml_edit::{DocumentMut, Item, TableLike, Value};

use crate::model::ConfigError;

/// Substrings that identify a secret-bearing configuration key (case-insensitive).
const SECRET_KEY_MARKERS: [&str; 12] = [
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "api_key",
    "api-key",
    "apikey",
    "access_key",
    "private_key",
    "credential",
    "authorization",
];

/// Returns `true` when `key` looks like a secret-bearing field name.
#[must_use]
pub fn is_secret_key_name(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_KEY_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Returns `true` when `value` is a safe Keychain or environment-variable reference rather than
/// a plaintext secret.
///
/// Accepted forms:
/// - `keychain:<service>/<account>` (or `keychain:<entry>` with non-empty identifier)
/// - `env:<VAR_NAME>`
/// - `$VAR_NAME`
/// - `${VAR_NAME}`
#[must_use]
pub fn is_secret_reference(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix("keychain:") {
        let rest = rest.trim();
        return !rest.is_empty() && !rest.chars().any(char::is_whitespace);
    }
    if let Some(rest) = trimmed.strip_prefix("env:") {
        return is_valid_env_ref_name(rest);
    }
    if let Some(rest) = trimmed.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        return is_valid_env_ref_name(rest);
    }
    if let Some(rest) = trimmed.strip_prefix('$') {
        return is_valid_env_ref_name(rest);
    }
    false
}

/// Returns `true` when `input` contains a URL with embedded credentials (`scheme://user:pass@host`).
#[must_use]
pub fn contains_url_credentials(input: &str) -> bool {
    let mut cursor = 0;
    while let Some(rel_scheme) = input[cursor..].find("://") {
        let authority_start = cursor + rel_scheme + 3;
        let rest = &input[authority_start..];
        let authority_end = rest
            .char_indices()
            .find(|(_, ch)| {
                ch.is_ascii_whitespace() || matches!(ch, '/' | '?' | '#' | '"' | '\'' | ',' | ';')
            })
            .map_or(rest.len(), |(idx, _)| idx);
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let userinfo = &authority[..at_pos];
            if let Some(colon_pos) = userinfo.find(':') {
                let secret = &userinfo[colon_pos + 1..];
                if !secret.is_empty() && !is_secret_reference(secret) {
                    return true;
                }
            }
        }
        cursor = authority_start + authority_end;
    }
    false
}

/// Rejects Git remote URLs containing embedded plaintext credentials (`https://user:pass@host/...`).
///
/// # Errors
/// Returns [`ConfigError::Validation`] if `url` embeds a plaintext credential in its authority.
pub fn validate_git_remote_url_no_credentials(url: &str) -> Result<(), ConfigError> {
    if contains_url_credentials(url) {
        return Err(ConfigError::Validation {
            field: "git_url",
            reason: "embedded plaintext credentials in Git URL are forbidden; use OS keychain or SSH agent"
                .to_owned(),
        });
    }
    Ok(())
}

/// Walks a parsed TOML document and rejects any plaintext secret values or embedded URL
/// credentials.
///
/// Secret-bearing keys (such as `password`, `token`, `api_key`, `secret`) are rejected unless
/// their value is an explicit Keychain or environment-variable reference ([`is_secret_reference`]).
///
/// # Errors
/// Returns [`ConfigError::Validation`] when a plaintext secret or URL credential is detected.
pub fn validate_no_plaintext_secrets_in_toml(doc: &DocumentMut) -> Result<(), ConfigError> {
    validate_table(doc.as_table())
}

fn validate_table(table: &dyn TableLike) -> Result<(), ConfigError> {
    for (key, item) in table.iter() {
        let secret_key = is_secret_key_name(key);
        validate_item(key, item, secret_key)?;
    }
    Ok(())
}

fn validate_item(key: &str, item: &Item, secret_key: bool) -> Result<(), ConfigError> {
    match item {
        Item::Table(sub) => validate_table(sub),
        Item::ArrayOfTables(arr) => {
            for tbl in arr {
                validate_table(tbl)?;
            }
            Ok(())
        }
        Item::Value(val) => validate_value(key, val, secret_key),
        Item::None => Ok(()),
    }
}

fn validate_value(key: &str, val: &Value, secret_key: bool) -> Result<(), ConfigError> {
    match val {
        Value::String(formatted) => {
            let text = formatted.value().as_str();
            if contains_url_credentials(text) {
                return Err(ConfigError::Validation {
                    field: "secrets",
                    reason: format!(
                        "key `{key}` contains embedded URL credentials; store secrets in OS keychain or env references"
                    ),
                });
            }
            if secret_key && !is_secret_reference(text) {
                return Err(ConfigError::Validation {
                    field: "secrets",
                    reason: format!(
                        "plaintext secret for key `{key}` is forbidden; use a keychain: or $ENV_VAR reference"
                    ),
                });
            }
            Ok(())
        }
        Value::InlineTable(inline) => validate_table(inline),
        Value::Array(arr) => {
            for elem in arr {
                validate_value(key, elem, secret_key)?;
            }
            Ok(())
        }
        Value::Integer(_) | Value::Float(_) | Value::Boolean(_) | Value::Datetime(_) => {
            if secret_key {
                return Err(ConfigError::Validation {
                    field: "secrets",
                    reason: format!(
                        "plaintext secret for key `{key}` is forbidden; use a keychain: or $ENV_VAR reference"
                    ),
                });
            }
            Ok(())
        }
    }
}

fn is_valid_env_ref_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "unit tests assert clear failure messages"
)]
mod tests {
    use toml_edit::DocumentMut;

    use super::{
        contains_url_credentials, is_secret_key_name, is_secret_reference,
        validate_git_remote_url_no_credentials, validate_no_plaintext_secrets_in_toml,
    };

    #[test]
    fn recognizes_keychain_and_env_secret_references() {
        assert!(is_secret_reference("keychain:kova/db-prod"));
        assert!(is_secret_reference("env:OPENAI_API_KEY"));
        assert!(is_secret_reference("$GITHUB_TOKEN"));
        assert!(is_secret_reference("${AWS_SECRET_ACCESS_KEY}"));

        assert!(!is_secret_reference(""));
        assert!(!is_secret_reference("hunter2"));
        assert!(!is_secret_reference("sk-live-123456"));
        assert!(!is_secret_reference("keychain:"));
        assert!(!is_secret_reference("keychain:has space"));
        assert!(!is_secret_reference("$123BAD"));
        assert!(!is_secret_reference("${}"));
    }

    #[test]
    fn detects_url_credentials_and_rejects_git_remote_passwords() {
        assert!(contains_url_credentials(
            "https://alice:topsecret@github.com/org/repo.git"
        ));
        assert!(!contains_url_credentials("https://github.com/org/repo.git"));
        assert!(!contains_url_credentials(
            "ssh://git@github.com/org/repo.git"
        ));
        assert!(!contains_url_credentials(
            "https://alice:$GIT_TOKEN@github.com/org/repo.git"
        ));

        assert!(
            validate_git_remote_url_no_credentials("https://bob:s3cr3t@example.com/app.git")
                .is_err()
        );
        assert!(validate_git_remote_url_no_credentials("https://example.com/app.git").is_ok());
    }

    #[test]
    fn rejects_plaintext_secrets_in_toml_while_allowing_references() {
        assert!(is_secret_key_name("api_key"));
        assert!(is_secret_key_name("DB_PASSWORD"));
        assert!(!is_secret_key_name("font_family"));

        let bad_doc: DocumentMut = r#"
[editor]
font_size = 13.0
api_key = "sk-plaintext-leak"
"#
        .parse()
        .expect("valid toml");
        assert!(validate_no_plaintext_secrets_in_toml(&bad_doc).is_err());

        let url_doc: DocumentMut = r#"
[http.environments.dev]
baseUrl = "https://admin:hunter2@api.example.com"
"#
        .parse()
        .expect("valid toml");
        assert!(validate_no_plaintext_secrets_in_toml(&url_doc).is_err());

        let ok_doc: DocumentMut = r#"
[http.environments.dev]
api_key = "keychain:kova/dev-api"
auth_token = "${DEV_TOKEN}"
baseUrl = "https://api.example.com"
"#
        .parse()
        .expect("valid toml");
        assert!(validate_no_plaintext_secrets_in_toml(&ok_doc).is_ok());
    }
}
