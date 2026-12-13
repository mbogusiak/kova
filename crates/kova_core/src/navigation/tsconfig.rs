//! Headless `tsconfig.json` / `jsconfig.json` path-alias parser and TypeScript/JavaScript
//! module specifier resolver (`KOVA-130`).
//!
//! Supports JSONC (`//` line comments, `/* */` block comments, trailing commas), local
//! `"extends"` inheritance, `compilerOptions.baseUrl`, and `compilerOptions.paths` wildcards
//! (`@/*`, `~/*`, etc.) so Go to Definition can resolve workspace aliases instantaneously even
//! without an active `typescript-language-server`.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// Maximum `"extends"` inheritance chain depth to prevent pathological recursion.
const MAX_EXTENDS_DEPTH: usize = 8;

/// Extensions probed when resolving an extensionless TypeScript/JavaScript import specifier.
const PROBE_EXTENSIONS: &[&str] = &["tsx", "ts", "jsx", "js", "mts", "cts", "mjs", "cjs", "d.ts"];

/// Directory index filenames probed when a specifier points to a directory.
const INDEX_FILES: &[&str] = &[
    "index.tsx",
    "index.ts",
    "index.jsx",
    "index.js",
    "index.mts",
    "index.mjs",
    "index.d.ts",
];

/// Parsed `compilerOptions.baseUrl` and `compilerOptions.paths` from `tsconfig.json` / `jsconfig.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsConfigPaths {
    /// Resolved `compilerOptions.baseUrl` directory, if configured.
    pub base_url: Option<PathBuf>,
    /// Base directory used to resolve `compilerOptions.paths` targets (`baseUrl` when set,
    /// otherwise the directory containing the config file that defined `paths`).
    pub paths_base_dir: PathBuf,
    /// Ordered `(pattern, targets)` entries from `compilerOptions.paths`.
    pub paths: Vec<(String, Vec<String>)>,
}

/// Import specifier (and optional imported symbol name) extracted at a cursor offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsImportTarget {
    /// Raw module specifier string (e.g. `"@/components/Button"` or `"./utils"`).
    pub specifier: String,
    /// Exported symbol name to locate inside the resolved file, if known.
    pub symbol_name: Option<String>,
}

/// Strips JSONC `//` line comments, `/* ... */` block comments, and trailing commas before
/// `}` / `]` while preserving string literals verbatim.
#[must_use]
pub fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                no_comments.push(b as char);
                no_comments.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            if let Some(ch) = input[i..].chars().next() {
                no_comments.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }

        if b == b'"' {
            in_string = true;
            no_comments.push('"');
            i += 1;
            continue;
        }

        // Line comment `// ...`
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment `/* ... */`
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }

        if let Some(ch) = input[i..].chars().next() {
            no_comments.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    strip_trailing_commas(&no_comments)
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                out.push(b as char);
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            if let Some(ch) = input[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }

        if b == b',' {
            let mut look = i + 1;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if matches!(bytes.get(look), Some(b'}' | b']')) {
                i += 1;
                continue;
            }
        }

        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Parses a single `tsconfig.json` / `jsconfig.json` string (JSONC) relative to `config_dir`.
#[must_use]
pub fn parse_tsconfig_str(raw: &str, config_dir: &Path) -> Option<TsConfigPaths> {
    let clean = strip_jsonc(raw);
    let value: serde_json::Value = serde_json::from_str(&clean).ok()?;
    let compiler_opts = value.get("compilerOptions").and_then(|v| v.as_object());

    let base_url = compiler_opts
        .and_then(|opts| opts.get("baseUrl"))
        .and_then(|v| v.as_str())
        .map(|rel| normalize_path(&config_dir.join(rel)));

    let paths = compiler_opts
        .and_then(|opts| opts.get("paths"))
        .and_then(|v| v.as_object())
        .map(|map| {
            map.iter()
                .filter_map(|(pattern, targets)| {
                    let list: Vec<String> = targets
                        .as_array()?
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect();
                    (!list.is_empty()).then(|| (pattern.clone(), list))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let paths_base_dir = base_url
        .clone()
        .unwrap_or_else(|| normalize_path(config_dir));

    Some(TsConfigPaths {
        base_url,
        paths_base_dir,
        paths,
    })
}

/// Discovers and loads the nearest `tsconfig.json` or `jsconfig.json` for `from_file` within
/// `project_root`, following local relative `"extends"` chains.
#[must_use]
pub fn load_tsconfig_paths(project_root: &Path, from_file: &Path) -> Option<TsConfigPaths> {
    let config_path = find_nearest_tsconfig(project_root, from_file)?;
    let mut visited = HashSet::new();
    load_tsconfig_file(&config_path, &mut visited, 0)
}

fn find_nearest_tsconfig(project_root: &Path, from_file: &Path) -> Option<PathBuf> {
    let root = normalize_path(project_root);
    let start_dir = if from_file.is_dir() {
        normalize_path(from_file)
    } else {
        from_file
            .parent()
            .map_or_else(|| root.clone(), normalize_path)
    };

    let mut current = start_dir;
    loop {
        for name in ["tsconfig.json", "jsconfig.json"] {
            let candidate = current.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if current == root {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        let parent_buf = parent.to_path_buf();
        if parent_buf == current || !current.starts_with(&root) {
            break;
        }
        current = parent_buf;
    }

    for name in ["tsconfig.json", "jsconfig.json"] {
        let candidate = root.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn load_tsconfig_file(
    config_path: &Path,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) -> Option<TsConfigPaths> {
    if depth >= MAX_EXTENDS_DEPTH {
        return None;
    }
    let normalized = normalize_path(config_path);
    if !visited.insert(normalized.clone()) {
        return None;
    }
    let raw = std::fs::read_to_string(&normalized).ok()?;
    let config_dir = normalized.parent().unwrap_or_else(|| Path::new(""));
    let clean = strip_jsonc(&raw);
    let value: serde_json::Value = serde_json::from_str(&clean).ok()?;

    let parent_cfg = value
        .get("extends")
        .and_then(|v| v.as_str())
        .and_then(|ext| resolve_local_extends(config_dir, ext))
        .and_then(|ext_path| load_tsconfig_file(&ext_path, visited, depth + 1));

    let own = parse_tsconfig_str(&raw, config_dir)?;
    let has_own_paths = value
        .get("compilerOptions")
        .and_then(|v| v.get("paths"))
        .is_some();

    let Some(parent) = parent_cfg else {
        return Some(own);
    };

    let base_url = own.base_url.or(parent.base_url);
    let (paths, paths_base_dir) = if has_own_paths {
        let base = base_url
            .clone()
            .unwrap_or_else(|| normalize_path(config_dir));
        (own.paths, base)
    } else {
        let base = base_url.clone().unwrap_or(parent.paths_base_dir);
        (parent.paths, base)
    };

    Some(TsConfigPaths {
        base_url,
        paths_base_dir,
        paths,
    })
}

fn resolve_local_extends(config_dir: &Path, extends_spec: &str) -> Option<PathBuf> {
    if !extends_spec.starts_with('.') {
        return None;
    }
    let direct = normalize_path(&config_dir.join(extends_spec));
    if direct.is_file() {
        return Some(direct);
    }
    let with_json = normalize_path(&config_dir.join(format!("{extends_spec}.json")));
    if with_json.is_file() {
        return Some(with_json);
    }
    None
}

/// Resolves a TypeScript/JavaScript import `specifier` (relative `./Foo`, `../bar`, or a
/// `tsconfig.json` / `jsconfig.json` path alias such as `@/components/Button`) to an existing
/// file on disk.
#[must_use]
pub fn resolve_ts_import_path(
    project_root: &Path,
    from_file: &Path,
    specifier: &str,
) -> Option<PathBuf> {
    let trimmed = specifier.trim();
    if trimmed.is_empty() {
        return None;
    }

    let abs_from = if from_file.is_absolute() {
        normalize_path(from_file)
    } else {
        normalize_path(&project_root.join(from_file))
    };

    // 1. Relative imports (`./...`, `../...`, `.`, `..`).
    if trimmed == "." || trimmed == ".." || trimmed.starts_with("./") || trimmed.starts_with("../")
    {
        let base_dir = abs_from.parent().unwrap_or(project_root);
        return probe_ts_candidate(&base_dir.join(trimmed));
    }

    // 2. `tsconfig.json` / `jsconfig.json` `paths` aliases and `baseUrl`.
    if let Some(tsconfig) = load_tsconfig_paths(project_root, &abs_from) {
        if let Some(resolved) = resolve_via_paths(&tsconfig, trimmed) {
            return Some(resolved);
        }
        if let Some(base_url) = &tsconfig.base_url
            && let Some(resolved) = probe_ts_candidate(&base_url.join(trimmed))
        {
            return Some(resolved);
        }
    }

    None
}

fn resolve_via_paths(tsconfig: &TsConfigPaths, specifier: &str) -> Option<PathBuf> {
    // Prefer exact matches first, then wildcard matches with the longest prefix (matching tsc).
    let mut best_wildcard: Option<(usize, &str, &[String])> = None;

    for (pattern, targets) in &tsconfig.paths {
        if let Some((prefix, suffix)) = pattern.split_once('*') {
            if specifier.len() >= prefix.len() + suffix.len()
                && specifier.starts_with(prefix)
                && specifier.ends_with(suffix)
            {
                let matched = &specifier[prefix.len()..specifier.len() - suffix.len()];
                let replace = best_wildcard.is_none_or(|(best_len, _, _)| prefix.len() > best_len);
                if replace {
                    best_wildcard = Some((prefix.len(), matched, targets.as_slice()));
                }
            }
        } else if pattern == specifier {
            for target in targets {
                if let Some(found) = probe_ts_candidate(&tsconfig.paths_base_dir.join(target)) {
                    return Some(found);
                }
            }
        }
    }

    if let Some((_, matched, targets)) = best_wildcard {
        for target in targets {
            let expanded = target.replace('*', matched);
            if let Some(found) = probe_ts_candidate(&tsconfig.paths_base_dir.join(expanded)) {
                return Some(found);
            }
        }
    }

    None
}

fn probe_ts_candidate(raw_candidate: &Path) -> Option<PathBuf> {
    let candidate = normalize_path(raw_candidate);
    if candidate.is_file() {
        return Some(candidate);
    }

    // TypeScript ESM allows importing `.ts`/`.tsx` via `.js`/`.jsx` extension.
    if let Some(ext) = candidate.extension().and_then(|e| e.to_str()) {
        let alt_exts: &[&str] = match ext {
            "js" => &["ts", "tsx", "d.ts"],
            "jsx" => &["tsx", "ts"],
            "mjs" => &["mts", "d.mts"],
            "cjs" => &["cts", "d.cts"],
            _ => &[],
        };
        for alt in alt_exts {
            let swapped = replace_extension(&candidate, alt);
            if swapped.is_file() {
                return Some(swapped);
            }
        }
    }

    // Probe standard TS/JS extensions appended to the base path.
    let base_os = candidate.as_os_str();
    for ext in PROBE_EXTENSIONS {
        let mut with_ext = base_os.to_os_string();
        with_ext.push(".");
        with_ext.push(ext);
        let path = PathBuf::from(with_ext);
        if path.is_file() {
            return Some(path);
        }
    }

    // Probe directory index files.
    if candidate.is_dir() {
        for index in INDEX_FILES {
            let path = candidate.join(index);
            if path.is_file() {
                return Some(path);
            }
        }
    }

    None
}

fn replace_extension(path: &Path, new_ext: &str) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default();
    let mut name = stem.to_os_string();
    name.push(".");
    name.push(new_ext);
    path.with_file_name(name)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                out.push(comp.as_os_str());
            }
        }
    }
    out
}

/// Extracts a TypeScript/JavaScript import specifier at `cursor_byte` — either when the cursor is
/// directly inside an import/export/require string literal, or when the cursor is on an identifier
/// imported from a module in the same file.
#[must_use]
pub fn extract_ts_import_at_cursor(source: &str, cursor_byte: usize) -> Option<TsImportTarget> {
    if cursor_byte > source.len() || !source.is_char_boundary(cursor_byte) {
        return None;
    }

    // 1. Cursor directly inside a quoted string on an import/export/require line.
    if let Some(specifier) = quoted_import_specifier_at_cursor(source, cursor_byte) {
        return Some(TsImportTarget {
            specifier,
            symbol_name: None,
        });
    }

    // 2. Cursor on an identifier that is imported in this file.
    let ident = identifier_at_byte(source, cursor_byte)?;
    find_import_for_identifier(source, &ident)
}

fn quoted_import_specifier_at_cursor(source: &str, cursor_byte: usize) -> Option<String> {
    let line_start = source[..cursor_byte].rfind('\n').map_or(0, |idx| idx + 1);
    let line_end = source[cursor_byte..]
        .find('\n')
        .map_or(source.len(), |idx| cursor_byte + idx);
    let line = &source[line_start..line_end];
    let rel = cursor_byte - line_start;
    let bytes = line.as_bytes();

    // Find enclosing single or double quote on this line.
    let mut quote_char = None;
    let mut open_idx = None;
    for (idx, &b) in bytes.iter().enumerate() {
        if let Some(q) = quote_char {
            if b == b'\\' {
                continue;
            }
            if b == q {
                if let Some(start) = open_idx
                    && rel >= start
                    && rel <= idx
                {
                    let prefix = line[..start].trim_end();
                    let is_import_context = prefix.ends_with("from")
                        || prefix.ends_with("import")
                        || prefix.ends_with("import(")
                        || prefix.ends_with("require(");
                    if is_import_context {
                        let inner = &line[start + 1..idx];
                        if !inner.is_empty() {
                            return Some(inner.to_owned());
                        }
                    }
                }
                quote_char = None;
                open_idx = None;
            }
        } else if b == b'\'' || b == b'"' {
            quote_char = Some(b);
            open_idx = Some(idx);
        }
    }
    None
}

fn identifier_at_byte(source: &str, cursor_byte: usize) -> Option<String> {
    let bytes = source.as_bytes();
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let mut start = cursor_byte.min(bytes.len());
    if start == bytes.len() || !is_id(bytes[start]) {
        if start > 0 && is_id(bytes[start - 1]) {
            start -= 1;
        } else {
            return None;
        }
    }
    while start > 0 && is_id(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = start;
    while end < bytes.len() && is_id(bytes[end]) {
        end += 1;
    }
    (end > start).then(|| source[start..end].to_owned())
}

fn find_import_for_identifier(source: &str, ident: &str) -> Option<TsImportTarget> {
    for raw_line in source.lines() {
        let line = raw_line.trim();
        let Some(rest) = line.strip_prefix("import") else {
            continue;
        };
        if !rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '{' || c == '*') {
            continue;
        }
        let Some((clause_raw, from_tail)) = rest.rsplit_once("from") else {
            continue;
        };
        let specifier = extract_first_quoted(from_tail)?;
        let clause = clause_raw
            .trim()
            .strip_prefix("type")
            .map_or(clause_raw.trim(), str::trim);

        // Namespace import: `import * as UI from '...'`
        if let Some(ns_rest) = clause.strip_prefix('*')
            && let Some(alias) = ns_rest.trim().strip_prefix("as").map(str::trim)
            && alias == ident
        {
            return Some(TsImportTarget {
                specifier,
                symbol_name: None,
            });
        }

        // Split optional default import and `{ named, ... }` clause.
        let (default_part, named_part) = if let Some(brace_idx) = clause.find('{') {
            (&clause[..brace_idx], Some(&clause[brace_idx..]))
        } else {
            (clause, None)
        };

        let default_ident = default_part.trim().trim_end_matches(',').trim();
        if !default_ident.is_empty() && default_ident == ident {
            return Some(TsImportTarget {
                specifier,
                symbol_name: Some(ident.to_owned()),
            });
        }

        if let Some(named_block) = named_part
            && let Some(end_brace) = named_block.find('}')
        {
            let inner = &named_block[1..end_brace];
            for item in inner.split(',') {
                let entry = item.trim();
                let entry = entry.strip_prefix("type ").map_or(entry, str::trim);
                if entry.is_empty() {
                    continue;
                }
                if let Some((orig, alias)) = entry.split_once(" as ") {
                    if alias.trim() == ident {
                        return Some(TsImportTarget {
                            specifier,
                            symbol_name: Some(orig.trim().to_owned()),
                        });
                    }
                } else if entry == ident {
                    return Some(TsImportTarget {
                        specifier,
                        symbol_name: Some(ident.to_owned()),
                    });
                }
            }
        }
    }
    None
}

fn extract_first_quoted(tail: &str) -> Option<String> {
    let bytes = tail.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\'' || b == b'"' {
            let rest = &tail[idx + 1..];
            let end = rest.find(b as char)?;
            let inner = &rest[..end];
            if !inner.is_empty() {
                return Some(inner.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(root: &Path, rel: &str, content: &str) -> PathBuf {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(&full, content).expect("write fixture file");
        full
    }

    #[test]
    fn strip_jsonc_handles_comments_trailing_commas_and_urls_in_strings() {
        let raw = r#"{
            // line comment
            "compilerOptions": {
                /* block comment */
                "baseUrl": ".",
                "paths": {
                    "@/*": ["src/*"], // inline comment
                    "url/*": ["https://example.com/*"],
                },
            },
        }"#;
        let clean = strip_jsonc(raw);
        let parsed: serde_json::Value =
            serde_json::from_str(&clean).expect("stripped JSONC parses cleanly");
        assert_eq!(parsed["compilerOptions"]["baseUrl"], ".");
        assert_eq!(
            parsed["compilerOptions"]["paths"]["url/*"][0],
            "https://example.com/*"
        );
    }

    #[test]
    fn resolve_ts_import_path_supports_at_alias_baseurl_index_tsx_and_jsonc() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();

        write_file(
            root,
            "tsconfig.json",
            r#"{
                // Next.js / Vite style tsconfig with comments & trailing commas
                "compilerOptions": {
                    "baseUrl": ".",
                    /* path aliases */
                    "paths": {
                        "@/*": ["src/*"],
                        "~/*": ["src/shared/*"],
                    },
                },
            }"#,
        );
        let from_file = write_file(
            root,
            "src/pages/Home.tsx",
            "export const Home = () => null;",
        );
        let button = write_file(
            root,
            "src/components/Button/index.tsx",
            "export function Button() {}",
        );
        let utils = write_file(root, "src/shared/format.ts", "export const fmt = () => '';");
        let sibling = write_file(
            root,
            "src/pages/Header.tsx",
            "export const Header = () => null;",
        );
        let types = write_file(root, "src/types/api.d.ts", "export interface Api {}");

        assert_eq!(
            resolve_ts_import_path(root, &from_file, "@/components/Button"),
            Some(button)
        );
        assert_eq!(
            resolve_ts_import_path(root, &from_file, "~/format"),
            Some(utils.clone())
        );
        assert_eq!(
            resolve_ts_import_path(root, &from_file, "src/shared/format"),
            Some(utils)
        );
        assert_eq!(
            resolve_ts_import_path(root, &from_file, "./Header"),
            Some(sibling)
        );
        assert_eq!(
            resolve_ts_import_path(root, &from_file, "@/types/api"),
            Some(types)
        );
    }

    #[test]
    fn resolve_ts_import_path_follows_local_extends() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();

        write_file(
            root,
            "tsconfig.base.json",
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@ui/*": ["packages/ui/src/*"]
                    }
                }
            }"#,
        );
        write_file(
            root,
            "apps/web/tsconfig.json",
            r#"{
                "extends": "../../tsconfig.base.json"
            }"#,
        );
        let from_file = write_file(root, "apps/web/src/App.tsx", "");
        let card = write_file(
            root,
            "packages/ui/src/Card.tsx",
            "export const Card = () => null;",
        );

        assert_eq!(
            resolve_ts_import_path(root, &from_file, "@ui/Card"),
            Some(card)
        );
    }

    #[test]
    fn extract_ts_import_at_cursor_handles_specifiers_and_imported_symbols() {
        let src = "import { Button as PrimaryBtn } from '@/components/Button';\nexport const x = <PrimaryBtn />;\n";
        let spec_offset = src.find("@/components").expect("specifier") + 3;
        assert_eq!(
            extract_ts_import_at_cursor(src, spec_offset),
            Some(TsImportTarget {
                specifier: "@/components/Button".to_owned(),
                symbol_name: None,
            })
        );

        let jsx_offset = src.find("<PrimaryBtn").expect("jsx usage") + 2;
        assert_eq!(
            extract_ts_import_at_cursor(src, jsx_offset),
            Some(TsImportTarget {
                specifier: "@/components/Button".to_owned(),
                symbol_name: Some("Button".to_owned()),
            })
        );
    }
}
