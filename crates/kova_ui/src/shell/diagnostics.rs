//! Shell side of compilation and unresolved-symbol highlighting (`KOVA-076`): keeps the four
//! diagnostic tiers per document, merges them, and pushes the result to every editor showing
//! the document, to its tab colour and to the `Problems` tab.

use std::path::{Path, PathBuf};

use gpui::{Context, Hsla};
use kova_core::diagnostics::{DiagnosticSeverity, EditorDiagnostic};
use kova_core::navigation::SourceLanguageKind;

use super::WorkspaceShell;
use crate::diagnostics::{
    DocumentDiagnosticsState, LspDiagnosticInput, editor_diagnostics_to_problems, highest_severity,
};
use crate::dock::{ProblemEntry, ProblemSeverity};
use crate::document::{LocalAnalysisRequest, LocalAnalysisSink};
use crate::editor::EditorDiagnostic as InlineDiagnostic;
use crate::theme::{KovaTheme, hsla_from_rgba};

impl WorkspaceShell {
    /// Installs the host resolver for instant local unresolved-symbol analysis (`KOVA-076`).
    pub fn set_local_analysis_sink(&mut self, sink: LocalAnalysisSink) {
        self.local_analysis_sink = Some(sink);
    }

    /// Merged diagnostics currently shown for document `key` (`KOVA-076`).
    #[must_use]
    pub fn document_diagnostics(&self, key: &Path) -> &[EditorDiagnostic] {
        self.merged_diagnostics.get(key).map_or(&[], Vec::as_slice)
    }

    /// Applies a local semantic analysis reply; replies for an older request or buffer revision
    /// are dropped.
    pub fn apply_local_diagnostics(
        &mut self,
        request_id: u64,
        path: &Path,
        revision: u64,
        diagnostics: Vec<EditorDiagnostic>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.pending_local_analysis.get(path) != Some(&request_id) {
            return;
        }
        self.pending_local_analysis.remove(path);
        let current = self.documents.get(path).map(|b| b.version().as_u64());
        if current != Some(revision) {
            return;
        }
        let state = self
            .document_diagnostics
            .entry(path.to_path_buf())
            .or_default();
        state.local_semantic = diagnostics;
        state.local_revision = Some(revision);
        self.push_document_diagnostics(path, cx);
    }

    /// Replaces the language-server diagnostics of `path` (absolute or document key).
    pub fn set_lsp_diagnostics(
        &mut self,
        path: &Path,
        version: Option<i32>,
        diagnostics: Vec<LspDiagnosticInput>,
        cx: &mut Context<'_, Self>,
    ) {
        let key = self.diagnostic_key_for(path);
        let state = self.document_diagnostics.entry(key.clone()).or_default();
        if matches!((state.lsp_version, version), (Some(stored), Some(incoming)) if incoming < stored)
        {
            return;
        }
        state.lsp = diagnostics;
        state.lsp_version = version;
        self.push_document_diagnostics(&key, cx);
    }

    /// Stores the build problems of `file` (project-relative) as editor diagnostics.
    pub(super) fn set_build_diagnostics(
        &mut self,
        file: &str,
        problems: Vec<ProblemEntry>,
        cx: &mut Context<'_, Self>,
    ) {
        let key = self.diagnostic_key_for(Path::new(file));
        self.document_diagnostics
            .entry(key.clone())
            .or_default()
            .build = problems;
        self.push_document_diagnostics(&key, cx);
    }

    /// Clears build diagnostics of every document.
    pub(super) fn clear_build_diagnostics(&mut self, cx: &mut Context<'_, Self>) {
        let keys: Vec<PathBuf> = self
            .document_diagnostics
            .iter_mut()
            .filter(|(_, state)| !state.build.is_empty())
            .map(|(key, state)| {
                state.build.clear();
                key.clone()
            })
            .collect();
        for key in keys {
            self.push_document_diagnostics(&key, cx);
        }
    }

    /// Stores Tree-sitter syntax errors of `key`.
    pub(super) fn set_syntax_diagnostics(
        &mut self,
        key: &Path,
        diagnostics: Vec<EditorDiagnostic>,
        cx: &mut Context<'_, Self>,
    ) {
        self.document_diagnostics
            .entry(key.to_path_buf())
            .or_default()
            .local_syntax = diagnostics;
        self.push_document_diagnostics(key, cx);
    }

    /// Sends JVM documents for local analysis and registered LSP documents for synchronization.
    pub(super) fn request_local_analysis(&mut self, key: &Path) {
        let is_jvm = matches!(
            SourceLanguageKind::from_path(key),
            SourceLanguageKind::Java | SourceLanguageKind::Kotlin
        );
        let is_js_or_dart = key
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "js" | "jsx"
                        | "ts"
                        | "tsx"
                        | "mjs"
                        | "cjs"
                        | "json"
                        | "css"
                        | "scss"
                        | "html"
                        | "dart"
                )
            });
        if !is_jvm && !is_js_or_dart {
            return;
        }
        let Some(sink) = self.local_analysis_sink.clone() else {
            return;
        };
        let Some(buffer) = self.documents.get(key) else {
            return;
        };
        let snapshot = buffer.snapshot();
        let request_id = self.next_local_analysis_request_id;
        self.next_local_analysis_request_id = request_id.wrapping_add(1);
        self.pending_local_analysis
            .insert(key.to_path_buf(), request_id);
        let open_buffers = self
            .documents
            .iter()
            .filter(|(path, _)| path.as_path() != key)
            .map(|(path, buf)| (path.clone(), buf.snapshot().text()))
            .collect();
        let workspace_files = self
            .project_tree
            .file_paths()
            .map(Path::to_path_buf)
            .collect();
        sink(LocalAnalysisRequest {
            request_id,
            project_root: self.project.root_owned(),
            source_path: key.to_path_buf(),
            revision: snapshot.version().as_u64(),
            source_text: snapshot.text(),
            open_buffers,
            workspace_files,
        });
    }

    /// Merges the tiers of `key` and pushes them to every editor showing the document, the tab
    /// colour cache and (for the active document) the `Problems` tab.
    pub(super) fn push_document_diagnostics(&mut self, key: &Path, cx: &mut Context<'_, Self>) {
        let merged = self.compute_merged_diagnostics(key);
        if merged.is_empty() {
            self.merged_diagnostics.remove(key);
        } else {
            self.merged_diagnostics
                .insert(key.to_path_buf(), merged.clone());
        }
        if let Some(document) = self.documents.get(key).cloned() {
            for state in self.panes.values() {
                for editor in state.editors.values() {
                    if editor.read(cx).shared_buffer().same_document(&document) {
                        let diagnostics = merged.clone();
                        let inline = to_inline_diagnostics(&merged);
                        editor.update(cx, |editor, cx| {
                            editor.set_diagnostics(inline, cx);
                            editor.set_highlight_diagnostics(diagnostics, cx);
                        });
                    }
                }
            }
        }
        if self.active_document_key().as_deref() == Some(key) {
            let label = key.to_string_lossy();
            self.bottom_panel
                .set_problems(editor_diagnostics_to_problems(&label, &merged));
        }
        cx.notify();
    }

    /// Merged diagnostics for a newly created editor of `key`.
    pub(super) fn initial_editor_diagnostics(&self, key: &Path) -> Vec<EditorDiagnostic> {
        self.compute_merged_diagnostics(key)
    }

    /// Highest diagnostic severity of `key`, used to colour its editor tab.
    pub(super) fn tab_diagnostic_severity(&self, key: &Path) -> Option<DiagnosticSeverity> {
        highest_severity(self.document_diagnostics(key))
    }

    /// Tab title colour of `key`: `diagnostic_error` with errors, `diagnostic_warning` with
    /// warnings only.
    pub(super) fn tab_diagnostic_color(&self, key: &Path, cx: &Context<'_, Self>) -> Option<Hsla> {
        let theme = cx.global::<KovaTheme>();
        let color = match self.tab_diagnostic_severity(key)? {
            DiagnosticSeverity::Error => theme.editor().diagnostic_error,
            DiagnosticSeverity::Warning | DiagnosticSeverity::Info => {
                theme.editor().diagnostic_warning
            }
        };
        Some(hsla_from_rgba(color))
    }

    /// Diagnostics of the active editor touching `range` (hover tooltip).
    pub(super) fn active_diagnostics_in_range(
        &self,
        range: &std::ops::Range<usize>,
        cx: &Context<'_, Self>,
    ) -> Vec<EditorDiagnostic> {
        self.active_editor().map_or_else(Vec::new, |editor| {
            editor
                .read(cx)
                .state()
                .diagnostics_in_range(range)
                .into_iter()
                .cloned()
                .collect()
        })
    }

    /// Drops diagnostic state of documents that are no longer open (build problems are kept so
    /// reopened files still show them).
    pub(super) fn prune_document_diagnostics(&mut self) {
        let documents = &self.documents;
        self.document_diagnostics.retain(|key, state| {
            if documents.contains_key(key) {
                return true;
            }
            state.local_syntax.clear();
            state.local_semantic.clear();
            state.local_revision = None;
            !state.is_empty()
        });
        self.merged_diagnostics
            .retain(|key, _| documents.contains_key(key));
        self.pending_local_analysis
            .retain(|key, _| documents.contains_key(key));
    }

    fn compute_merged_diagnostics(&self, key: &Path) -> Vec<EditorDiagnostic> {
        let Some(state) = self
            .document_diagnostics
            .get(key)
            .filter(|state| !state.is_empty())
        else {
            return Vec::new();
        };
        let Some(buffer) = self.documents.get(key) else {
            return Vec::new();
        };
        state.merged(&buffer.snapshot().text())
    }

    /// Maps an absolute path inside the open project to its project-relative document key.
    fn diagnostic_key_for(&self, path: &Path) -> PathBuf {
        if path.is_absolute()
            && let Some(root) = self.project.root()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel = rel.to_path_buf();
            if self.documents.contains_key(&rel) || !self.documents.contains_key(path) {
                return rel;
            }
        }
        path.to_path_buf()
    }
}

/// Gutter Quick Fix entries (`KOVA-081`) for merged diagnostics. Squiggles are left to the
/// text runs, which already carry the wavy underline.
pub(super) fn to_inline_diagnostics(diagnostics: &[EditorDiagnostic]) -> Vec<InlineDiagnostic> {
    diagnostics
        .iter()
        .map(|d| InlineDiagnostic {
            row: d.line.saturating_sub(1),
            byte_range: d.range.clone(),
            severity: match d.severity {
                DiagnosticSeverity::Error => ProblemSeverity::Error,
                DiagnosticSeverity::Warning | DiagnosticSeverity::Info => ProblemSeverity::Warning,
            },
            message: d.message.clone(),
            has_quick_fix: true,
            squiggle: false,
        })
        .collect()
}

/// Re-exported for the shell's state struct.
pub(super) type DiagnosticsByDocument =
    std::collections::HashMap<PathBuf, DocumentDiagnosticsState>;
