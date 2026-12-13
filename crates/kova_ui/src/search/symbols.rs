//! Project-wide symbol indexing for *Search Everywhere* (`KOVA-132`).
//!
//! Extracts React components, custom `use*` hooks, TypeScript interfaces/types/enums, classes,
//! functions, and exported constants from open buffers and scanned workspace `.ts`/`.tsx`/`.js`/
//! `.jsx` files using [`kova_syntax::extract_structure`].

use std::collections::HashSet;
use std::hash::BuildHasher;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use kova_buffer::Buffer;
use kova_syntax::{
    LanguageRegistry, SyntaxEngine, SyntaxEngineConfig, detect_language, extract_structure,
};
use kova_theme::SyntaxLanguage;

use super::{SearchEntry, SearchEntryKind, SearchTarget};
use crate::dock::structure::kind_icon;
use crate::dock::{StructureModel, StructureSymbolItem};

/// Maximum number of workspace JS/TS files parsed per Search Everywhere index pass.
pub const MAX_INDEXED_JS_TS_FILES: usize = 500;
/// Maximum total symbol entries emitted per Search Everywhere index pass.
pub const MAX_INDEXED_JS_TS_SYMBOLS: usize = 5_000;
/// Maximum file size on disk (`1 MiB`) considered for JS/TS symbol indexing.
const MAX_INDEX_FILE_BYTES: u64 = 1024 * 1024;

/// Returns `true` when `path` has a JavaScript or TypeScript file extension (`.js`, `.jsx`,
/// `.mjs`, `.cjs`, `.ts`, `.tsx`).
#[must_use]
pub fn is_js_ts_source_path(path: &Path) -> bool {
    matches!(
        detect_language(path),
        Some(SyntaxLanguage::JavaScript | SyntaxLanguage::TypeScript)
    )
}

/// Returns `true` when `kind_label` represents a type-like or React component symbol that should
/// also appear in the `Classes` scope of *Search Everywhere*.
#[must_use]
pub fn is_type_like_symbol_kind(kind_label: &str) -> bool {
    matches!(
        kind_label,
        "Class" | "Interface" | "Enum" | "Record" | "Object" | "Annotation" | "Type" | "Component"
    )
}

/// Converts flattened [`StructureSymbolItem`]s for `path` into [`SearchEntry`] rows (`Symbol` and,
/// for type-like/component declarations, `Class`).
pub fn append_structure_search_entries<S: BuildHasher>(
    path: Option<&Path>,
    items: &[StructureSymbolItem],
    seen_classes: &mut HashSet<(String, Option<PathBuf>), S>,
    entries: &mut Vec<SearchEntry>,
) {
    let file_name = path.map_or_else(
        || "Current File".to_owned(),
        |p| {
            p.file_name().map_or_else(
                || p.to_string_lossy().into_owned(),
                |n| n.to_string_lossy().into_owned(),
            )
        },
    );
    let path_owned = path.map(Path::to_path_buf);

    for item in items {
        let subtitle = format!("{} · {file_name}:{}", item.kind_label, item.line);
        let target = SearchTarget::Symbol {
            path: path_owned.clone(),
            line: item.line,
            col: item.col,
        };
        if is_type_like_symbol_kind(item.kind_label)
            && seen_classes.insert((item.name.clone(), path_owned.clone()))
        {
            entries.push(SearchEntry {
                kind: SearchEntryKind::Class,
                title: item.name.clone(),
                subtitle: subtitle.clone(),
                match_text: item.name.clone(),
                icon: kind_icon(item.kind_label),
                shortcut_hint: None,
                target: target.clone(),
            });
        }
        entries.push(SearchEntry {
            kind: SearchEntryKind::Symbol,
            title: item.name.clone(),
            subtitle,
            match_text: item.name.clone(),
            icon: kind_icon(item.kind_label),
            shortcut_hint: None,
            target,
        });
    }
}

/// Indexes JS/JSX/TS/TSX symbols across `open_buffers` (taking priority over disk) and remaining
/// `workspace_files` under `project_root`, skipping any path in `skip_paths` or inside build/
/// dependency directories (`node_modules`, `dist`, `build`, `.next`, `.git`, `target`).
///
/// Designed to run off the UI thread (or directly in headless tests).
#[must_use]
pub fn index_js_ts_project_symbols<S: BuildHasher>(
    open_buffers: &[(PathBuf, String)],
    project_root: Option<&Path>,
    workspace_files: &[PathBuf],
    skip_paths: &HashSet<PathBuf, S>,
    engine: Option<Arc<SyntaxEngine>>,
) -> Vec<SearchEntry> {
    let engine = if let Some(existing) = engine {
        existing
    } else {
        let Ok(registry) = LanguageRegistry::builtin() else {
            return Vec::new();
        };
        let config = SyntaxEngineConfig {
            worker_threads: 1,
            ..SyntaxEngineConfig::default()
        };
        let Ok(created) = SyntaxEngine::new(registry.clone(), config) else {
            return Vec::new();
        };
        Arc::new(created)
    };

    let mut entries = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = skip_paths.iter().cloned().collect();
    let mut seen_classes: HashSet<(String, Option<PathBuf>)> = HashSet::new();
    let mut indexed_files = 0usize;

    let mut sorted_open: Vec<&(PathBuf, String)> = open_buffers.iter().collect();
    sorted_open.sort_by(|a, b| a.0.cmp(&b.0));

    for (path, text) in sorted_open {
        if indexed_files >= MAX_INDEXED_JS_TS_FILES || entries.len() >= MAX_INDEXED_JS_TS_SYMBOLS {
            return entries;
        }
        let Some(lang) = js_ts_language(path) else {
            continue;
        };
        if !seen_paths.insert(path.clone()) {
            continue;
        }
        index_source_text(&engine, lang, path, text, &mut seen_classes, &mut entries);
        indexed_files += 1;
    }

    for rel_path in workspace_files {
        if indexed_files >= MAX_INDEXED_JS_TS_FILES || entries.len() >= MAX_INDEXED_JS_TS_SYMBOLS {
            break;
        }
        let Some(lang) = js_ts_language(rel_path) else {
            continue;
        };
        if has_ignored_directory(rel_path) || !seen_paths.insert(rel_path.clone()) {
            continue;
        }
        let abs = project_root.map_or_else(|| rel_path.clone(), |root| root.join(rel_path));
        let Ok(meta) = std::fs::metadata(&abs) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_INDEX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&abs) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        index_source_text(
            &engine,
            lang,
            rel_path,
            text,
            &mut seen_classes,
            &mut entries,
        );
        indexed_files += 1;
    }

    entries
}

fn js_ts_language(path: &Path) -> Option<SyntaxLanguage> {
    match detect_language(path) {
        Some(lang @ (SyntaxLanguage::JavaScript | SyntaxLanguage::TypeScript)) => Some(lang),
        _ => None,
    }
}

fn has_ignored_directory(path: &Path) -> bool {
    path.components().any(|comp| {
        matches!(
            comp,
            Component::Normal(name)
                if matches!(
                    name.to_str(),
                    Some(
                        "node_modules"
                            | ".git"
                            | "dist"
                            | "build"
                            | ".next"
                            | "target"
                            | "coverage"
                            | ".turbo"
                    )
                )
        )
    })
}

fn index_source_text(
    engine: &SyntaxEngine,
    language: SyntaxLanguage,
    path: &Path,
    text: &str,
    seen_classes: &mut HashSet<(String, Option<PathBuf>)>,
    entries: &mut Vec<SearchEntry>,
) {
    let snapshot = Buffer::from_text(text).snapshot();
    let Ok(tree) = engine.parse_sync(language, &snapshot, None) else {
        return;
    };
    let outline = extract_structure(&tree, &snapshot);
    let model = StructureModel::from_outline(&outline);
    append_structure_search_entries(Some(path), model.items(), seen_classes, entries);
}
