//! Secret redaction for Crash/Debug-to-Agent handoff payloads (`KOVA-106`).
//!
//! Redacts environment values, command arguments, process/debugger output, and database
//! credentials **before** preview rendering and **before** transmission to Herdr.

use std::collections::BTreeMap;

use kova_config::{is_secret_key_name, redact_sensitive_text};

/// Canonical replacement token for redacted secrets.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

const EXTRA_SECRET_MARKERS: [&str; 17] = [
    "pgpassword",
    "mysql_pwd",
    "db_pass",
    "db_password",
    "database_url",
    "connection_string",
    "conn_str",
    "x-api-key",
    "set-cookie",
    "cookie",
    "refresh_token",
    "signing_key",
    "encryption_key",
    "passphrase",
    "dsn",
    "pwd",
    "jwt",
];

const SECRET_ENV_SUBSTRINGS: [&str; 15] = [
    "pass",
    "pwd",
    "secret",
    "token",
    "key",
    "auth",
    "cred",
    "cookie",
    "dsn",
    "database_url",
    "connection_string",
    "conn_str",
    "jwt",
    "private",
    "bearer",
];

const SECRET_ARG_FLAGS: [&str; 18] = [
    "-p",
    "--pass",
    "--password",
    "--passwd",
    "--pwd",
    "--db-pass",
    "--db-password",
    "--token",
    "--access-token",
    "--api-key",
    "--apikey",
    "--secret",
    "--client-secret",
    "--auth",
    "--authorization",
    "--credential",
    "--dsn",
    "--database-url",
];

const TOKEN_PREFIXES: [&str; 12] = [
    "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "sk_live_", "sk_test_", "sk-", "xoxb-", "xoxp-",
    "xoxa-", "AIza",
];

/// Redacts secrets, credentials, tokens, PEM private keys, and DB connection passwords from free
/// text (process output, stack traces, debugger variable values, command lines).
///
/// Returns `(redacted_text, redaction_count)`.
#[must_use]
pub fn redact_handoff_text(input: &str) -> (String, usize) {
    let mut count = 0usize;
    let (after_pem, pem_count) = redact_pem_blocks(input);
    count += pem_count;

    let after_base = redact_sensitive_text(&after_pem);
    if after_base != after_pem {
        count += count_new_placeholders(&after_pem, &after_base);
    }

    let (after_extra, extra_count) = redact_extra_markers(&after_base);
    count += extra_count;

    let (after_bearer, bearer_count) = redact_bearer_or_basic(&after_extra);
    count += bearer_count;

    let (after_tokens, token_count) = redact_known_token_prefixes(&after_bearer);
    count += token_count;

    let (after_aws, aws_count) = redact_aws_access_keys(&after_tokens);
    count += aws_count;

    let (after_jwt, jwt_count) = redact_jwt_tokens(&after_aws);
    count += jwt_count;

    (after_jwt, count)
}

/// Redacts all secret-bearing environment variable values and any embedded credentials in
/// non-secret values.
///
/// Returns `(redacted_env, redaction_count)`.
#[must_use]
pub fn redact_env_map(env: &BTreeMap<String, String>) -> (BTreeMap<String, String>, usize) {
    let mut redacted = BTreeMap::new();
    let mut count = 0usize;

    for (key, value) in env {
        if is_handoff_secret_env_key(key) {
            if !value.is_empty() && value != REDACTED_PLACEHOLDER {
                count += 1;
            }
            redacted.insert(key.clone(), REDACTED_PLACEHOLDER.to_owned());
        } else {
            let (clean_val, n) = redact_handoff_text(value);
            count += n;
            redacted.insert(key.clone(), clean_val);
        }
    }

    (redacted, count)
}

/// Redacts secrets from command-line arguments, handling both `--flag=value` and `--flag value`
/// forms as well as embedded DB URLs and JVM `-D...password=...` properties.
///
/// Returns `(redacted_args, redaction_count)`.
#[must_use]
pub fn redact_command_args(args: &[String]) -> (Vec<String>, usize) {
    let mut out = Vec::with_capacity(args.len());
    let mut count = 0usize;
    let mut redact_next = false;

    for arg in args {
        if redact_next {
            redact_next = false;
            if arg != REDACTED_PLACEHOLDER {
                count += 1;
            }
            out.push(REDACTED_PLACEHOLDER.to_owned());
            continue;
        }

        let lower = arg.to_ascii_lowercase();
        if is_secret_standalone_flag(&lower) {
            redact_next = true;
            out.push(arg.clone());
            continue;
        }

        if let Some((flag, val)) = arg.split_once('=') {
            let flag_lower = flag.to_ascii_lowercase();
            let flag_key = flag_lower.trim_start_matches('-').trim_start_matches('d');
            if is_secret_standalone_flag(&flag_lower) || is_handoff_secret_env_key(flag_key) {
                if !val.is_empty() && val != REDACTED_PLACEHOLDER {
                    count += 1;
                }
                out.push(format!("{flag}={REDACTED_PLACEHOLDER}"));
                continue;
            }
        }

        let (clean, n) = redact_handoff_text(arg);
        count += n;
        out.push(clean);
    }

    (out, count)
}

/// Returns `true` when an environment variable name is considered secret-bearing for handoff.
#[must_use]
pub fn is_handoff_secret_env_key(key: &str) -> bool {
    if is_secret_key_name(key) {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    SECRET_ENV_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

fn is_secret_standalone_flag(flag_lower: &str) -> bool {
    SECRET_ARG_FLAGS.contains(&flag_lower)
}

fn count_new_placeholders(before: &str, after: &str) -> usize {
    let before_n = before.matches(REDACTED_PLACEHOLDER).count();
    let after_n = after.matches(REDACTED_PLACEHOLDER).count();
    after_n.saturating_sub(before_n).max(1)
}

fn redact_pem_blocks(input: &str) -> (String, usize) {
    let mut output = input.to_owned();
    let mut count = 0usize;
    let mut cursor = 0usize;

    while let Some(rel_start) = output[cursor..].find("-----BEGIN ") {
        let start = cursor + rel_start;
        let Some(header_end_rel) = output[start..].find("-----") else {
            break;
        };
        let after_first = start + header_end_rel + 5;
        let Some(second_dash_rel) = output[after_first..].find("-----") else {
            break;
        };
        let header_line = &output[start..after_first + second_dash_rel + 5];
        if !header_line.contains("PRIVATE KEY") {
            cursor = after_first + second_dash_rel + 5;
            continue;
        }
        let end_idx = output[start..]
            .find("-----END ")
            .map_or(output.len(), |end_rel| {
                let end_start = start + end_rel;
                output[end_start..]
                    .find('\n')
                    .map_or(output.len(), |nl| end_start + nl)
            });
        output.replace_range(start..end_idx, REDACTED_PLACEHOLDER);
        count += 1;
        cursor = start + REDACTED_PLACEHOLDER.len();
    }

    (output, count)
}

fn redact_extra_markers(input: &str) -> (String, usize) {
    let mut output = input.to_owned();
    let mut count = 0usize;

    for marker in EXTRA_SECRET_MARKERS {
        let mut cursor = 0usize;
        while let Some(rel) = output[cursor..].to_ascii_lowercase().find(marker) {
            let start = cursor + rel;
            // Require a non-alphanumeric boundary before short markers like `pwd` or `dsn`.
            if start > 0 {
                let prev = output[..start].chars().next_back();
                if prev.is_some_and(|ch| ch.is_ascii_alphanumeric()) {
                    cursor = start + marker.len();
                    continue;
                }
            }
            let after_marker = start + marker.len();
            let rest = &output[after_marker..];
            let mut offset = 0usize;
            let bytes = rest.as_bytes();
            if bytes.first().is_some_and(|b| *b == b'"' || *b == b'\'') {
                offset += 1;
            }
            while bytes.get(offset).is_some_and(|b| *b == b' ' || *b == b'\t') {
                offset += 1;
            }
            let Some(delim) = rest[offset..].chars().next() else {
                break;
            };
            if delim != '=' && delim != ':' {
                cursor = after_marker;
                continue;
            }
            offset += delim.len_utf8();
            while bytes.get(offset).is_some_and(|b| *b == b' ' || *b == b'\t') {
                offset += 1;
            }

            let mut value_start = after_marker + offset;
            let opening_quote = output[value_start..]
                .chars()
                .next()
                .filter(|ch| matches!(ch, '"' | '\''));
            if let Some(q) = opening_quote {
                value_start += q.len_utf8();
            }

            let value = &output[value_start..];
            let value_end = if let Some(q) = opening_quote {
                value
                    .char_indices()
                    .find(|(_, ch)| *ch == q || *ch == '\n' || *ch == '\r')
                    .map_or(value.len(), |(idx, _)| idx)
            } else {
                value
                    .char_indices()
                    .find(|(_, ch)| {
                        ch.is_ascii_whitespace()
                            || matches!(ch, ',' | ';' | '&' | '"' | '\'' | '}' | ']')
                    })
                    .map_or(value.len(), |(idx, _)| idx)
            };

            if value_end == 0 || &value[..value_end] == REDACTED_PLACEHOLDER {
                cursor = value_start + value_end;
                continue;
            }

            output.replace_range(value_start..value_start + value_end, REDACTED_PLACEHOLDER);
            count += 1;
            cursor = value_start + REDACTED_PLACEHOLDER.len();
        }
    }

    (output, count)
}

fn redact_bearer_or_basic(input: &str) -> (String, usize) {
    let mut output = input.to_owned();
    let mut count = 0usize;

    for scheme in ["bearer ", "basic "] {
        let mut cursor = 0usize;
        while let Some(rel) = output[cursor..].to_ascii_lowercase().find(scheme) {
            let start = cursor + rel;
            let val_start = start + scheme.len();
            let rest = &output[val_start..];
            let val_end = rest
                .char_indices()
                .find(|(_, ch)| {
                    ch.is_ascii_whitespace() || matches!(ch, '"' | '\'' | ',' | ';' | '}' | ']')
                })
                .map_or(rest.len(), |(idx, _)| idx);

            if val_end == 0 || &rest[..val_end] == REDACTED_PLACEHOLDER {
                cursor = val_start + val_end;
                continue;
            }

            output.replace_range(val_start..val_start + val_end, REDACTED_PLACEHOLDER);
            count += 1;
            cursor = val_start + REDACTED_PLACEHOLDER.len();
        }
    }

    (output, count)
}

fn redact_known_token_prefixes(input: &str) -> (String, usize) {
    let mut output = input.to_owned();
    let mut count = 0usize;

    for prefix in TOKEN_PREFIXES {
        let mut cursor = 0usize;
        while let Some(rel) = output[cursor..].find(prefix) {
            let start = cursor + rel;
            if start > 0 {
                let prev = output[..start].chars().next_back();
                if prev.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
                    cursor = start + prefix.len();
                    continue;
                }
            }
            let rest = &output[start..];
            let end_rel = rest
                .char_indices()
                .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')))
                .map_or(rest.len(), |(idx, _)| idx);

            // Require enough characters after the prefix to avoid false positives on short words.
            if end_rel <= prefix.len() + 6 {
                cursor = start + end_rel.max(1);
                continue;
            }

            output.replace_range(start..start + end_rel, REDACTED_PLACEHOLDER);
            count += 1;
            cursor = start + REDACTED_PLACEHOLDER.len();
        }
    }

    (output, count)
}

fn redact_aws_access_keys(input: &str) -> (String, usize) {
    let mut output = input.to_owned();
    let mut count = 0usize;
    let mut cursor = 0usize;

    while let Some(rel) = output[cursor..].find("AKIA") {
        let start = cursor + rel;
        let rest = &output[start..];
        let token_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            .count();
        if token_len == 20 {
            output.replace_range(start..start + token_len, REDACTED_PLACEHOLDER);
            count += 1;
            cursor = start + REDACTED_PLACEHOLDER.len();
        } else {
            cursor = start + 4;
        }
    }

    (output, count)
}

fn redact_jwt_tokens(input: &str) -> (String, usize) {
    let mut output = input.to_owned();
    let mut count = 0usize;
    let mut cursor = 0usize;

    while let Some(rel) = output[cursor..].find("eyJ") {
        let start = cursor + rel;
        let rest = &output[start..];
        let token_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            .count();
        let candidate = &rest[..token_len];
        let dot_count = candidate.bytes().filter(|b| *b == b'.').count();
        if dot_count == 2 && token_len >= 24 {
            output.replace_range(start..start + token_len, REDACTED_PLACEHOLDER);
            count += 1;
            cursor = start + REDACTED_PLACEHOLDER.len();
        } else {
            cursor = start + 3;
        }
    }

    (output, count)
}
