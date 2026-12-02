//! Headless Quick Fix (`Alt+Enter` / `Option+Enter`) resolver and edit builder (`KOVA-081`).
//!
//! Pure over [`BufferSnapshot`] and string/index inputs with zero GPUI or `tokio` dependencies:
//! - [`extract_quick_fix_context`] inspects the symbol under/adjacent to the caret, determines
//!   whether it is an unqualified call (`nonNull(`), a type reference (`Objects`, `List`), or a
//!   general identifier, and locates the enclosing class for `Create method`.
//! - [`QuickFixResolver::resolve`] builds deterministic [`QuickFixItem`] actions (`Import static
//!   method`, `Qualify static call`, `Import class`, `Create method`, `Rename reference`, and
//!   `Add to agent context`) with atomic [`CompletionTextEdit`]s and [`QuickFixPreview`]s.
//! - [`compose_quick_fix_edits`] converts an item's [`CompletionTextEdit`]s into disjoint buffer
//!   [`TextEdit`](kova_buffer::TextEdit)s via [`compose_completion_edits`] for a single Undo step.

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

use kova_buffer::BufferSnapshot;

use crate::completion::jdk_fallback::{JDK_FALLBACK_CLASSES, builtin_jdk_type_candidates};
use crate::completion::{
    CompletionTextEdit, ComposedCompletionEdit, compose_completion_edits, has_conflicting_import,
    import_edit_for_type, project_type_candidates, static_import_edit_for_member,
    type_requires_import,
};
use crate::navigation::SourceLanguageKind;
use crate::navigation::resolver::{
    ImportEntry, is_inside_comment_or_string, parse_package_and_imports,
};

const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Category of a Quick Fix / Intention item (`KOVA-081`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickFixKind {
    /// Insert `import static <fqcn>.<method>;` at the top of the file.
    ImportStaticMethod,
    /// Import `<fqcn>` (if needed) and qualify `method(` → `ClassName.method(`.
    QualifyStaticCall,
    /// Insert `import <fqcn>;` (or qualify inline if simple-name conflict exists).
    ImportClass,
    /// Generate a method stub inside the enclosing class/record/object.
    CreateMethod,
    /// Trigger in-place symbol rename (`refactor.rename`).
    RenameReference,
    /// Action provided asynchronously by LSP (`textDocument/codeAction`).
    LspCodeAction,
    /// Secondary action adding the symbol/location to agent context.
    AgentContext,
}

/// External symbol candidate passed into [`QuickFixResolver::resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickFixCandidate {
    /// A public/accessible static method from the workspace, JDK `.jmod`, or dependency `.jar`.
    StaticMethod {
        /// Canonical FQCN of the declaring class (`java.util.Objects`).
        owner_fqcn: String,
        /// Exact method name (`nonNull`).
        method_name: String,
        /// Optional parameter signature (`"(Object)"`).
        params_signature: Option<String>,
        /// Optional return type (`"boolean"`).
        return_type: Option<String>,
        /// Priority rank (lower ranks earlier).
        priority: u16,
    },
    /// A class, interface, enum, or record from the workspace, JDK `.jmod`, or dependency `.jar`.
    Type {
        /// Canonical FQCN (`java.util.List`).
        fqcn: String,
        /// Simple type name (`List`).
        simple_name: String,
        /// Priority rank (lower ranks earlier).
        priority: u16,
    },
}

/// Preview shown alongside the Quick Fix popup when `F1` is toggled (`KOVA-081`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickFixPreview {
    /// 1-based line number shown on the left gutter of the preview card (e.g. `14`).
    pub target_line: usize,
    /// One or more source lines illustrating the inserted/modified code.
    pub preview_lines: Vec<String>,
}

/// A single actionable Quick Fix entry in the popup list (`KOVA-081`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickFixItem {
    /// Stable deduplication identifier (e.g. `import_static:java.util.Objects.nonNull`).
    pub id: String,
    /// Semantic kind of quick fix.
    pub kind: QuickFixKind,
    /// Label rendered in the popup row.
    pub title: String,
    /// Optional right-aligned or secondary detail text.
    pub detail: Option<String>,
    /// Target FQCN when applicable (used to deduplicate Level-1 and Level-2 LSP imports).
    pub fqcn: Option<String>,
    /// Atomic UTF-16 edits applied in a single Undo step.
    pub edits: Vec<CompletionTextEdit>,
    /// Optional preview snippet shown on `F1`.
    pub preview: Option<QuickFixPreview>,
    /// `true` when rendered below the horizontal separator (e.g. `Add to agent context`).
    pub is_secondary: bool,
    /// `true` when the row renders the red lightbulb icon on the left.
    pub shows_lightbulb: bool,
    /// Opaque host index into pending LSP `CodeActionChoice`s (for [`QuickFixKind::LspCodeAction`]).
    pub lsp_action_index: Option<usize>,
}

/// Parsed cursor & surrounding code context for Quick Fix resolution (`KOVA-081`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickFixContext {
    /// Language of the active file.
    pub language: SourceLanguageKind,
    /// Identifier under or adjacent to the caret (`nonNull`, `Objects`, `List`).
    pub symbol: String,
    /// UTF-8 byte range of `symbol` in the buffer.
    pub symbol_range: Range<usize>,
    /// UTF-16 `(start_line, start_col, end_line, end_col)` of `symbol_range`.
    pub symbol_utf16_range: (usize, usize, usize, usize),
    /// `true` when `symbol` is called without receiver (`nonNull(...)`), not `new Type(...)` and
    /// not a method declaration.
    pub is_unqualified_call: bool,
    /// `true` when `symbol` looks like an unqualified type reference (`List`, `Objects`, `new Foo()`).
    pub is_type_like: bool,
    /// `true` when `symbol` is preceded by `.` or `::`.
    pub is_qualified: bool,
    /// Simple name of the enclosing `class`/`record`/`interface`/`enum`/`object`, if any.
    pub enclosing_class: Option<String>,
    /// 0-based UTF-16 `(line, col)` inside the enclosing class where a new method can be inserted.
    pub method_insert_utf16: Option<(usize, usize)>,
    /// Indentation used for generated methods in the enclosing class.
    pub method_indent: String,
    /// Package declared in the file, if any.
    pub package_name: Option<String>,
    /// Imports parsed from the file header.
    pub imports: Vec<ImportEntry>,
}

/// Extracts Quick Fix context around `cursor_byte` from `snap`, or `None` when the caret is not
/// on a valid non-keyword identifier (or is inside a comment/string).
#[must_use]
pub fn extract_quick_fix_context(
    snap: &BufferSnapshot,
    source_path: &Path,
    cursor_byte: usize,
) -> Option<QuickFixContext> {
    let language = SourceLanguageKind::from_path(source_path);
    let text = snap.text();
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let clamped = snap.clamp_byte_to_char_boundary(cursor_byte.min(bytes.len()));
    let symbol_range = identifier_range_near_cursor(bytes, clamped)?;
    let start_pt = snap.byte_to_point(symbol_range.start).ok()?;
    let line_start = snap.rope().line_to_byte(start_pt.row);
    let line_text = snap
        .line_slice(start_pt.row)
        .ok()
        .map(|s| s.chunks().collect::<String>())
        .unwrap_or_default();
    let rel = symbol_range.start.saturating_sub(line_start);
    if is_inside_comment_or_string(&line_text, rel, language) {
        return None;
    }
    let symbol = text.get(symbol_range.clone())?.to_owned();
    if symbol.is_empty() || language.is_keyword(&symbol) {
        return None;
    }

    let start_utf16 = snap.byte_to_utf16_point(symbol_range.start).ok()?;
    let end_utf16 = snap.byte_to_utf16_point(symbol_range.end).ok()?;
    let symbol_utf16_range = (
        start_utf16.row,
        start_utf16.column,
        end_utf16.row,
        end_utf16.column,
    );

    let prev_non_ws = prev_non_whitespace_byte(bytes, symbol_range.start);
    let is_qualified = match prev_non_ws {
        Some(idx) => {
            bytes[idx] == b'.' || (bytes[idx] == b':' && idx > 0 && bytes[idx - 1] == b':')
        }
        None => false,
    };

    let prev_word = prev_word_before(bytes, symbol_range.start);
    let preceded_by_new = prev_word.as_deref() == Some("new");

    let next_non_ws = next_non_whitespace_byte(bytes, symbol_range.end);
    let followed_by_paren = next_non_ws.is_some_and(|idx| bytes[idx] == b'(');

    let looks_like_method_decl = followed_by_paren
        && is_method_declaration_prefix(language, prev_word.as_deref(), bytes, symbol_range.start);

    let is_unqualified_call =
        !is_qualified && !preceded_by_new && followed_by_paren && !looks_like_method_decl;

    let starts_upper = symbol.chars().next().is_some_and(char::is_uppercase);
    let is_type_like = !is_qualified && (starts_upper || preceded_by_new);

    let enclosing = find_enclosing_type_and_insert_point(&text, symbol_range.start);
    let (enclosing_class, method_insert_byte, method_indent) = match enclosing {
        Some((name, insert_byte, indent)) => (Some(name), Some(insert_byte), indent),
        None => (None, None, "    ".to_owned()),
    };
    let method_insert_utf16 = method_insert_byte
        .and_then(|b| snap.byte_to_utf16_point(b).ok())
        .map(|pt| (pt.row, pt.column));

    let (package_name, imports) = parse_package_and_imports(&text, language);

    Some(QuickFixContext {
        language,
        symbol,
        symbol_range,
        symbol_utf16_range,
        is_unqualified_call,
        is_type_like,
        is_qualified,
        enclosing_class,
        method_insert_utf16,
        method_indent,
        package_name,
        imports,
    })
}

/// Stateless Level-1 Quick Fix resolver (`KOVA-081`).
#[derive(Debug, Clone, Copy, Default)]
pub struct QuickFixResolver;

impl QuickFixResolver {
    /// Resolves deterministic Quick Fix items for `cursor_byte` in `snap`.
    ///
    /// Combines workspace types, external [`QuickFixCandidate`]s (JDK `.jmod` + `.jar`s), and
    /// built-in `jdk_fallback` definitions without I/O or UI dependencies.
    #[must_use]
    pub fn resolve(
        snap: &BufferSnapshot,
        source_path: &Path,
        cursor_byte: usize,
        candidates: &[QuickFixCandidate],
        open_buffers: &[(PathBuf, String)],
        workspace_files: &[PathBuf],
    ) -> Vec<QuickFixItem> {
        let Some(ctx) = extract_quick_fix_context(snap, source_path, cursor_byte) else {
            return Vec::new();
        };
        let source_text = snap.text();
        let mut items: Vec<QuickFixItem> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        if ctx.is_unqualified_call
            && matches!(
                ctx.language,
                SourceLanguageKind::Java | SourceLanguageKind::Kotlin
            )
        {
            append_static_method_fixes(&ctx, &source_text, candidates, &mut items, &mut seen_ids);
        }

        if ctx.is_type_like
            && matches!(
                ctx.language,
                SourceLanguageKind::Java | SourceLanguageKind::Kotlin
            )
        {
            append_class_import_fixes(
                &ctx,
                &source_text,
                candidates,
                open_buffers,
                workspace_files,
                &mut items,
                &mut seen_ids,
            );
        }

        if ctx.is_unqualified_call
            && matches!(
                ctx.language,
                SourceLanguageKind::Java | SourceLanguageKind::Kotlin
            )
            && let (Some(class_name), Some((ins_line, ins_col))) =
                (&ctx.enclosing_class, ctx.method_insert_utf16)
        {
            let item = build_create_method_item(
                ctx.language,
                &ctx.symbol,
                class_name,
                ins_line,
                ins_col,
                &ctx.method_indent,
            );
            if seen_ids.insert(item.id.clone()) {
                items.push(item);
            }
        }

        let rename_id = format!("rename:{}", ctx.symbol);
        if seen_ids.insert(rename_id.clone()) {
            items.push(QuickFixItem {
                id: rename_id,
                kind: QuickFixKind::RenameReference,
                title: "Rename reference".to_owned(),
                detail: None,
                fqcn: None,
                edits: Vec::new(),
                preview: None,
                is_secondary: false,
                shows_lightbulb: true,
                lsp_action_index: None,
            });
        }

        items.push(QuickFixItem {
            id: "agent_context:add".to_owned(),
            kind: QuickFixKind::AgentContext,
            title: "Add to agent context".to_owned(),
            detail: None,
            fqcn: None,
            edits: Vec::new(),
            preview: None,
            is_secondary: true,
            shows_lightbulb: false,
            lsp_action_index: None,
        });

        items
    }
}

/// Composes `item_edits` into disjoint [`kova_buffer::TextEdit`]s applied in a single Undo step.
///
/// Uses [`compose_completion_edits`] internally so UTF-16 coordinates are resolved consistently
/// and overlapping/duplicate edits are discarded deterministically.
#[must_use]
pub fn compose_quick_fix_edits(
    snap: &BufferSnapshot,
    item_edits: &[CompletionTextEdit],
    fallback_caret: usize,
) -> ComposedCompletionEdit {
    if item_edits.is_empty() {
        return ComposedCompletionEdit {
            edits: Vec::new(),
            caret_after: fallback_caret.min(snap.len_bytes()),
        };
    }

    let Some((last, rest)) = item_edits.split_last() else {
        return ComposedCompletionEdit {
            edits: Vec::new(),
            caret_after: fallback_caret.min(snap.len_bytes()),
        };
    };

    let primary_start = crate::completion::types::utf16_line_col_to_byte(
        snap,
        last.start_utf16_line,
        last.start_utf16_col,
    );
    let primary_end = crate::completion::types::utf16_line_col_to_byte(
        snap,
        last.end_utf16_line,
        last.end_utf16_col,
    );
    let primary_range = primary_start.min(primary_end)..primary_start.max(primary_end);

    let composed = compose_completion_edits(
        snap,
        primary_range.clone(),
        &last.new_text,
        last.new_text.len(),
        rest,
    );

    // If every edit occurred strictly before the original caret (e.g. inserting an `import` line
    // in the file header), keep the caret on the user's original token shifted by the byte delta.
    let all_strictly_before_caret = composed
        .edits
        .iter()
        .all(|e| e.range.end <= fallback_caret && e.range.start < fallback_caret);
    let caret_after = if all_strictly_before_caret {
        let mut delta: isize = 0;
        for edit in &composed.edits {
            let new_len = isize::try_from(edit.replacement.len()).unwrap_or(0);
            let old_len = isize::try_from(edit.range.len()).unwrap_or(0);
            delta += new_len - old_len;
        }
        fallback_caret.saturating_add_signed(delta)
    } else {
        composed.caret_after
    };

    ComposedCompletionEdit {
        edits: composed.edits,
        caret_after,
    }
}

fn append_static_method_fixes(
    ctx: &QuickFixContext,
    source_text: &str,
    candidates: &[QuickFixCandidate],
    items: &mut Vec<QuickFixItem>,
    seen_ids: &mut HashSet<String>,
) {
    let mut static_owners: Vec<(u16, String)> = Vec::new();
    let mut seen_owners: HashSet<String> = HashSet::new();

    for cand in candidates {
        if let QuickFixCandidate::StaticMethod {
            owner_fqcn,
            method_name,
            priority,
            ..
        } = cand
            && method_name == &ctx.symbol
            && seen_owners.insert(owner_fqcn.clone())
        {
            static_owners.push((*priority, owner_fqcn.clone()));
        }
    }

    for cls in JDK_FALLBACK_CLASSES {
        let has_static = cls
            .members
            .iter()
            .any(|m| m.is_static && m.name == ctx.symbol);
        if has_static && seen_owners.insert(cls.fqcn.to_owned()) {
            let prio = if cls.fqcn == "java.util.Objects" {
                0
            } else if cls.fqcn.starts_with("java.util.") {
                3
            } else {
                4
            };
            static_owners.push((prio, cls.fqcn.to_owned()));
        }
    }

    static_owners.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    for (_, owner_fqcn) in static_owners {
        if let Some(import_edit) =
            static_import_edit_for_member(source_text, ctx.language, &owner_fqcn, &ctx.symbol)
        {
            let id = format!("import_static:{owner_fqcn}.{}", ctx.symbol);
            if seen_ids.insert(id.clone()) {
                let preview = preview_from_edit(&import_edit);
                items.push(QuickFixItem {
                    id,
                    kind: QuickFixKind::ImportStaticMethod,
                    title: format!("Import static method '{owner_fqcn}.{}()'", ctx.symbol),
                    detail: None,
                    fqcn: Some(format!("{owner_fqcn}.{}", ctx.symbol)),
                    edits: vec![import_edit],
                    preview: Some(preview),
                    is_secondary: false,
                    shows_lightbulb: true,
                    lsp_action_index: None,
                });
            }
        }

        let qualify_id = format!("qualify_static:{owner_fqcn}.{}", ctx.symbol);
        if seen_ids.insert(qualify_id.clone()) {
            let simple_owner = owner_fqcn.rsplit('.').next().unwrap_or(&owner_fqcn);
            let conflict = has_conflicting_import(&ctx.imports, simple_owner, &owner_fqcn);
            let mut edits = Vec::new();
            let qualifier = if conflict {
                owner_fqcn.as_str()
            } else {
                if let Some(type_import) =
                    import_edit_for_type(source_text, ctx.language, &owner_fqcn)
                {
                    edits.push(type_import);
                }
                simple_owner
            };
            let qualified_call = format!("{qualifier}.{}", ctx.symbol);
            let (sl, sc, el, ec) = ctx.symbol_utf16_range;
            let call_edit = CompletionTextEdit {
                start_utf16_line: sl,
                start_utf16_col: sc,
                end_utf16_line: el,
                end_utf16_col: ec,
                new_text: qualified_call.clone(),
            };
            let preview = edits.first().map_or_else(
                || QuickFixPreview {
                    target_line: sl + 1,
                    preview_lines: vec![format!("{qualified_call}(...)")],
                },
                preview_from_edit,
            );
            edits.push(call_edit);

            items.push(QuickFixItem {
                id: qualify_id,
                kind: QuickFixKind::QualifyStaticCall,
                title: format!("Qualify static call '{owner_fqcn}.{}()'", ctx.symbol),
                detail: None,
                fqcn: Some(owner_fqcn),
                edits,
                preview: Some(preview),
                is_secondary: false,
                shows_lightbulb: true,
                lsp_action_index: None,
            });
        }
    }
}

fn append_class_import_fixes(
    ctx: &QuickFixContext,
    source_text: &str,
    candidates: &[QuickFixCandidate],
    open_buffers: &[(PathBuf, String)],
    workspace_files: &[PathBuf],
    items: &mut Vec<QuickFixItem>,
    seen_ids: &mut HashSet<String>,
) {
    let mut type_fqcns: Vec<(u16, String)> = Vec::new();
    let mut seen_fqcns: HashSet<String> = HashSet::new();

    for cand in candidates {
        if let QuickFixCandidate::Type {
            fqcn,
            simple_name,
            priority,
        } = cand
            && simple_name == &ctx.symbol
            && seen_fqcns.insert(fqcn.clone())
        {
            type_fqcns.push((*priority, fqcn.clone()));
        }
    }

    for proj in project_type_candidates(ctx.language, open_buffers, workspace_files) {
        if proj.simple_name == ctx.symbol && seen_fqcns.insert(proj.fqcn.clone()) {
            type_fqcns.push((1, proj.fqcn));
        }
    }

    for builtin in builtin_jdk_type_candidates() {
        if builtin.simple_name == ctx.symbol && seen_fqcns.insert(builtin.fqcn.clone()) {
            type_fqcns.push((2, builtin.fqcn));
        }
    }

    type_fqcns.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    for (_, fqcn) in type_fqcns {
        let simple = fqcn.rsplit('.').next().unwrap_or(&fqcn);
        let conflict = has_conflicting_import(&ctx.imports, simple, &fqcn);
        if conflict {
            let id = format!("qualify_class:{fqcn}");
            if seen_ids.insert(id.clone()) {
                let (sl, sc, el, ec) = ctx.symbol_utf16_range;
                let edit = CompletionTextEdit {
                    start_utf16_line: sl,
                    start_utf16_col: sc,
                    end_utf16_line: el,
                    end_utf16_col: ec,
                    new_text: fqcn.clone(),
                };
                items.push(QuickFixItem {
                    id,
                    kind: QuickFixKind::ImportClass,
                    title: format!("Use qualified name '{fqcn}'"),
                    detail: Some("name conflict".to_owned()),
                    fqcn: Some(fqcn.clone()),
                    edits: vec![edit],
                    preview: Some(QuickFixPreview {
                        target_line: sl + 1,
                        preview_lines: vec![fqcn],
                    }),
                    is_secondary: false,
                    shows_lightbulb: true,
                    lsp_action_index: None,
                });
            }
            continue;
        }

        if !type_requires_import(
            ctx.language,
            ctx.package_name.as_deref(),
            &ctx.imports,
            &fqcn,
        ) {
            continue;
        }
        let Some(edit) = import_edit_for_type(source_text, ctx.language, &fqcn) else {
            continue;
        };
        let id = format!("import_class:{fqcn}");
        if seen_ids.insert(id.clone()) {
            let preview = preview_from_edit(&edit);
            items.push(QuickFixItem {
                id,
                kind: QuickFixKind::ImportClass,
                title: format!("Import class '{fqcn}'"),
                detail: None,
                fqcn: Some(fqcn),
                edits: vec![edit],
                preview: Some(preview),
                is_secondary: false,
                shows_lightbulb: true,
                lsp_action_index: None,
            });
        }
    }
}

fn build_create_method_item(
    lang: SourceLanguageKind,
    method_name: &str,
    class_name: &str,
    ins_line: usize,
    ins_col: usize,
    indent: &str,
) -> QuickFixItem {
    let body = match lang {
        SourceLanguageKind::Kotlin => {
            format!("\n{indent}private fun {method_name}() {{\n{indent}}}\n")
        }
        _ => format!("\n{indent}private void {method_name}() {{\n{indent}}}\n"),
    };
    let edit = CompletionTextEdit {
        start_utf16_line: ins_line,
        start_utf16_col: ins_col,
        end_utf16_line: ins_line,
        end_utf16_col: ins_col,
        new_text: body,
    };
    let preview = preview_from_edit(&edit);
    QuickFixItem {
        id: format!("create_method:{class_name}.{method_name}"),
        kind: QuickFixKind::CreateMethod,
        title: format!("Create method '{method_name}' in '{class_name}'"),
        detail: None,
        fqcn: None,
        edits: vec![edit],
        preview: Some(preview),
        is_secondary: false,
        shows_lightbulb: true,
        lsp_action_index: None,
    }
}

fn preview_from_edit(edit: &CompletionTextEdit) -> QuickFixPreview {
    let leading_newlines = edit.new_text.chars().take_while(|c| *c == '\n').count();
    let target_line = edit.start_utf16_line + 1 + leading_newlines;
    let preview_lines: Vec<String> = edit
        .new_text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .skip_while(|l| l.trim().is_empty())
        .map(str::to_owned)
        .collect();
    let preview_lines = if preview_lines.is_empty() {
        vec![edit.new_text.trim().to_owned()]
    } else {
        preview_lines
    };
    QuickFixPreview {
        target_line,
        preview_lines,
    }
}

/// Finds the identifier spanning `cursor`, immediately before `cursor`, or directly before an
/// opening `(` when the caret sits right inside `foo(|)`.
fn identifier_range_near_cursor(bytes: &[u8], cursor: usize) -> Option<Range<usize>> {
    let mut probe = cursor.min(bytes.len());
    let at_ident = bytes.get(probe).is_some_and(|&b| is_ident_byte(b));
    let prev_ident = probe > 0 && bytes.get(probe - 1).is_some_and(|&b| is_ident_byte(b));
    if !at_ident && !prev_ident {
        // Support `nonNull(|)` where caret sits right inside the empty parens.
        if probe > 0 && bytes[probe - 1] == b'(' {
            probe -= 1;
        }
        while probe > 0 && bytes[probe - 1].is_ascii_whitespace() {
            probe -= 1;
        }
        if probe == 0 || !is_ident_byte(bytes[probe - 1]) {
            return None;
        }
    }

    let mut start = probe;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = probe;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    if start >= end || bytes[start].is_ascii_digit() {
        return None;
    }
    Some(start..end)
}

fn prev_non_whitespace_byte(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut i = pos.min(bytes.len());
    while i > 0 {
        i -= 1;
        if !bytes[i].is_ascii_whitespace() {
            return Some(i);
        }
    }
    None
}

fn next_non_whitespace_byte(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut i = pos.min(bytes.len());
    while i < bytes.len() {
        if !bytes[i].is_ascii_whitespace() {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn prev_word_before(bytes: &[u8], pos: usize) -> Option<String> {
    let end_idx = prev_non_whitespace_byte(bytes, pos)?;
    if !is_ident_byte(bytes[end_idx]) {
        return None;
    }
    let mut start = end_idx;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    std::str::from_utf8(&bytes[start..=end_idx])
        .ok()
        .map(str::to_owned)
}

fn is_method_declaration_prefix(
    lang: SourceLanguageKind,
    prev_word: Option<&str>,
    bytes: &[u8],
    symbol_start: usize,
) -> bool {
    if lang == SourceLanguageKind::Kotlin && prev_word == Some("fun") {
        return true;
    }
    let Some(word) = prev_word else {
        return false;
    };
    if matches!(
        word,
        "void"
            | "boolean"
            | "byte"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "char"
            | "class"
            | "interface"
            | "enum"
            | "record"
    ) {
        return true;
    }
    // Check `ReturnType methodName(` where ReturnType is an identifier not preceded by `=`, `(`,
    // `return`, `,`, `?`, `:`, etc.
    if matches!(
        word,
        "return" | "throw" | "if" | "while" | "for" | "switch" | "case" | "else" | "yield"
    ) {
        return false;
    }
    if let Some(word_end) = prev_non_whitespace_byte(bytes, symbol_start) {
        let mut word_start = word_end;
        while word_start > 0 && is_ident_byte(bytes[word_start - 1]) {
            word_start -= 1;
        }
        if let Some(before) = prev_non_whitespace_byte(bytes, word_start) {
            return matches!(bytes[before], b';' | b'{' | b'}')
                || word.chars().next().is_some_and(char::is_uppercase)
                    && matches!(
                        prev_word_before(bytes, word_start).as_deref(),
                        Some(
                            "public"
                                | "private"
                                | "protected"
                                | "static"
                                | "final"
                                | "abstract"
                                | "synchronized"
                                | "default"
                        )
                    );
        }
    }
    false
}

/// Finds the innermost enclosing class/record/interface/enum/object containing `cursor_byte`
/// and computes the byte offset just before its closing `}` (at the start of the closing `}` line
/// if indented, else right before `}`), along with the member indentation string.
fn find_enclosing_type_and_insert_point(
    text: &str,
    cursor_byte: usize,
) -> Option<(String, usize, String)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    // Stack of (class_name, open_brace_depth_after_push, class_indent)
    let mut type_stack: Vec<(String, usize, String)> = Vec::new();
    let mut pending_type: Option<(String, String)> = None;
    let mut enclosing_at_cursor: Option<(String, usize, String)> = None;

    let mut lex = LexMode::Code;

    while i < len {
        if i == cursor_byte && enclosing_at_cursor.is_none() {
            enclosing_at_cursor = type_stack.last().cloned();
        }
        let b = bytes[i];
        if let Some(next) = advance_non_code(bytes, i, &mut lex) {
            i = next;
            continue;
        }

        if is_ident_byte(b) && !b.is_ascii_digit() {
            let start = i;
            while i < len && is_ident_byte(bytes[i]) {
                i += 1;
            }
            if let Some(decl) = read_type_decl(text, start, i) {
                pending_type = Some(decl);
            }
            continue;
        }

        if b == b';' {
            pending_type = None;
        } else if b == b'{' {
            brace_depth += 1;
            if let Some((name, indent)) = pending_type.take() {
                type_stack.push((name, brace_depth, indent));
            }
        } else if b == b'}' {
            if let Some((name, target_depth, indent)) = type_stack.last()
                && brace_depth == *target_depth
            {
                let popped = (name.clone(), *target_depth, indent.clone());
                type_stack.pop();
                if i >= cursor_byte
                    && enclosing_at_cursor
                        .as_ref()
                        .is_some_and(|(enc_name, enc_depth, _)| {
                            enc_name == &popped.0 && *enc_depth == popped.1
                        })
                {
                    let insert_byte = line_start_if_whitespace_before(bytes, i);
                    return Some((popped.0, insert_byte, popped.2));
                }
            }
            brace_depth = brace_depth.saturating_sub(1);
        }
        i += 1;
    }

    None
}

/// Lexical mode used to skip comments and literals while scanning braces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexMode {
    Code,
    LineComment,
    BlockComment,
    Str,
    Char,
}

/// Advances past non-code bytes (comments, string/char literals), updating `lex`.
/// Returns the next index when the byte at `i` was consumed, or `None` for plain code.
fn advance_non_code(bytes: &[u8], i: usize, lex: &mut LexMode) -> Option<usize> {
    let len = bytes.len();
    let b = bytes[i];
    match *lex {
        LexMode::LineComment => {
            if b == b'\n' {
                *lex = LexMode::Code;
            }
            Some(i + 1)
        }
        LexMode::BlockComment => {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                *lex = LexMode::Code;
                return Some(i + 2);
            }
            Some(i + 1)
        }
        LexMode::Str | LexMode::Char => {
            if b == b'\\' {
                return Some((i + 2).min(len));
            }
            let close = if *lex == LexMode::Str { b'"' } else { b'\'' };
            if b == close {
                *lex = LexMode::Code;
            }
            Some(i + 1)
        }
        LexMode::Code => {
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                *lex = LexMode::LineComment;
                Some(i + 2)
            } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                *lex = LexMode::BlockComment;
                Some(i + 2)
            } else if b == b'"' {
                *lex = LexMode::Str;
                Some(i + 1)
            } else if b == b'\'' {
                *lex = LexMode::Char;
                Some(i + 1)
            } else {
                None
            }
        }
    }
}

/// If `text[start..end]` is a type keyword followed by a name, returns the name and member indent.
fn read_type_decl(text: &str, start: usize, end: usize) -> Option<(String, String)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let word = std::str::from_utf8(&bytes[start..end]).ok()?;
    if !matches!(word, "class" | "record" | "interface" | "enum" | "object") {
        return None;
    }
    let mut j = end;
    while j < len && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= len || !is_ident_byte(bytes[j]) || bytes[j].is_ascii_digit() {
        return None;
    }
    let name_start = j;
    while j < len && is_ident_byte(bytes[j]) {
        j += 1;
    }
    let name = std::str::from_utf8(&bytes[name_start..j]).ok()?;
    if name == "class" {
        return None;
    }
    let line_indent = line_indent_at(text, start);
    Some((name.to_owned(), format!("{line_indent}    ")))
}

fn line_indent_at(text: &str, byte_pos: usize) -> String {
    let before = &text[..byte_pos.min(text.len())];
    let line_start = before.rfind('\n').map_or(0, |idx| idx + 1);
    text[line_start..byte_pos]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn line_start_if_whitespace_before(bytes: &[u8], brace_idx: usize) -> usize {
    let mut line_start = brace_idx;
    while line_start > 0 && bytes[line_start - 1] != b'\n' {
        line_start -= 1;
    }
    if bytes[line_start..brace_idx]
        .iter()
        .all(u8::is_ascii_whitespace)
    {
        line_start
    } else {
        brace_idx
    }
}

#[cfg(test)]
mod tests {
    use kova_buffer::Buffer;

    use super::*;

    fn apply_item(text: &str, item: &QuickFixItem, caret: usize) -> (String, usize) {
        let mut buf = Buffer::from_text(text);
        let snap = buf.snapshot();
        let composed = compose_quick_fix_edits(&snap, &item.edits, caret);
        assert!(
            buf.apply_edits(&composed.edits).is_ok(),
            "failed to apply quick fix edits"
        );
        (buf.snapshot().text(), composed.caret_after)
    }

    #[test]
    fn resolves_import_static_qualify_create_method_and_rename_for_unqualified_call() {
        let src = "\
package com.acme;

import java.util.List;

public class AccountingService {
    public void verify(Object cmd) {
        nonNull(cmd);
    }
}
";
        let buf = Buffer::from_text(src);
        let snap = buf.snapshot();
        let caret = src.find("nonNull").expect("nonNull") + 2;
        let candidates = vec![QuickFixCandidate::StaticMethod {
            owner_fqcn: "org.apache.commons.lang3.stream.Streams".to_owned(),
            method_name: "nonNull".to_owned(),
            params_signature: Some("(Object)".to_owned()),
            return_type: Some("boolean".to_owned()),
            priority: 2,
        }];

        let items = QuickFixResolver::resolve(
            &snap,
            Path::new("src/main/java/com/acme/AccountingService.java"),
            caret,
            &candidates,
            &[],
            &[],
        );

        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Import static method 'java.util.Objects.nonNull()'",
                "Qualify static call 'java.util.Objects.nonNull()'",
                "Import static method 'org.apache.commons.lang3.stream.Streams.nonNull()'",
                "Qualify static call 'org.apache.commons.lang3.stream.Streams.nonNull()'",
                "Create method 'nonNull' in 'AccountingService'",
                "Rename reference",
                "Add to agent context",
            ]
        );

        // Apply Import static method (Objects)
        let (after_static, caret_after_static) = apply_item(src, &items[0], caret);
        assert!(after_static.contains("import static java.util.Objects.nonNull;\n"));
        assert!(after_static.contains("nonNull(cmd);"));
        assert!(caret_after_static > caret);

        // Apply Qualify static call (Streams)
        let (after_qualify, _) = apply_item(src, &items[3], caret);
        assert!(after_qualify.contains("import org.apache.commons.lang3.stream.Streams;\n"));
        assert!(after_qualify.contains("Streams.nonNull(cmd);"));

        // Apply Create method
        let (after_create, _) = apply_item(src, &items[4], caret);
        assert!(after_create.contains("    private void nonNull() {\n    }\n"));
    }

    #[test]
    fn skips_duplicate_static_import_when_already_imported_or_wildcarded() {
        let explicit = "\
package com.acme;

import static java.util.Objects.nonNull;

class App {
    void f(Object x) { nonNull(x); }
}
";
        let buf = Buffer::from_text(explicit);
        let items = QuickFixResolver::resolve(
            &buf.snapshot(),
            Path::new("App.java"),
            explicit.find("nonNull(").expect("call") + 2,
            &[],
            &[],
            &[],
        );
        assert!(
            !items
                .iter()
                .any(|i| i.kind == QuickFixKind::ImportStaticMethod
                    && i.title.contains("java.util.Objects")),
            "explicit static import must not be offered again"
        );

        let wildcard = "\
package com.acme;

import static java.util.Objects.*;

class App {
    void f(Object x) { nonNull(x); }
}
";
        let buf2 = Buffer::from_text(wildcard);
        let items2 = QuickFixResolver::resolve(
            &buf2.snapshot(),
            Path::new("App.java"),
            wildcard.find("nonNull(").expect("call") + 2,
            &[],
            &[],
            &[],
        );
        assert!(
            !items2
                .iter()
                .any(|i| i.kind == QuickFixKind::ImportStaticMethod
                    && i.title.contains("java.util.Objects")),
            "wildcard static import must not be offered again"
        );
    }

    #[test]
    fn import_class_handles_normal_import_and_simple_name_conflict() {
        let normal = "package com.acme;\n\nclass App {\n    List<String> items;\n}\n";
        let buf = Buffer::from_text(normal);
        let caret = normal.find("List").expect("List") + 2;
        let items =
            QuickFixResolver::resolve(&buf.snapshot(), Path::new("App.java"), caret, &[], &[], &[]);
        let import_list = items
            .iter()
            .find(|i| {
                i.kind == QuickFixKind::ImportClass && i.title == "Import class 'java.util.List'"
            })
            .expect("Import class java.util.List");
        let (after, _) = apply_item(normal, import_list, caret);
        assert!(after.contains("import java.util.List;\n"));

        // Conflict: java.awt.List is already imported, so java.util.List must qualify inline.
        let conflict =
            "package com.acme;\n\nimport java.awt.List;\n\nclass App {\n    List items;\n}\n";
        let buf2 = Buffer::from_text(conflict);
        let caret2 = conflict.rfind("List").expect("List") + 2;
        let items2 = QuickFixResolver::resolve(
            &buf2.snapshot(),
            Path::new("App.java"),
            caret2,
            &[],
            &[],
            &[],
        );
        let qualify_list = items2
            .iter()
            .find(|i| {
                i.kind == QuickFixKind::ImportClass && i.fqcn.as_deref() == Some("java.util.List")
            })
            .expect("Conflicting ImportClass must offer FQCN qualification");
        let (after2, _) = apply_item(conflict, qualify_list, caret2);
        assert!(after2.contains("java.util.List items;"));
        assert!(!after2.contains("import java.util.List;"));
    }

    #[test]
    fn supports_caret_inside_empty_parens_and_kotlin_syntax() {
        let kt = "package com.acme\n\nclass Service {\n    fun run(x: Any?) {\n        nonNull()\n    }\n}\n";
        let buf = Buffer::from_text(kt);
        let caret = kt.find("nonNull()").expect("call") + "nonNull(".len();
        let items = QuickFixResolver::resolve(
            &buf.snapshot(),
            Path::new("Service.kt"),
            caret,
            &[],
            &[],
            &[],
        );
        let import_static = items
            .iter()
            .find(|i| i.kind == QuickFixKind::ImportStaticMethod)
            .expect("kotlin import");
        let (after_import, _) = apply_item(kt, import_static, caret);
        assert!(after_import.contains("import java.util.Objects.nonNull\n"));

        let create_fn = items
            .iter()
            .find(|i| i.kind == QuickFixKind::CreateMethod)
            .expect("kotlin create method");
        let (after_create, _) = apply_item(kt, create_fn, caret);
        assert!(after_create.contains("private fun nonNull() {"));
    }
}
