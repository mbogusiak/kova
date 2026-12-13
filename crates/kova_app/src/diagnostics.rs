//! Host side of compilation and unresolved-symbol highlighting (`KOVA-076`):
//!
//! - [`IndexSymbolResolver`] answers `kova_core`'s [`SymbolTypeResolver`] queries from the
//!   workspace [`JvmIndexSnapshot`], the on-demand JDK `.jmod` index and dependency `.jar`s,
//!   so unresolved symbols are flagged without `jdt.ls`.
//! - [`local_analysis_sink`] runs [`analyze_local_diagnostics`] off the UI thread and emits
//!   [`AppEvent::LocalDiagnostics`].
//! - [`forward_session_diagnostics`] bridges [`SessionEvent::DiagnosticsUpdated`] from a
//!   [`JdtlsSessionManager`] into [`AppEvent::LspDiagnostics`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use kova_buffer::{Buffer, Utf16Point, Utf16Range};
use kova_core::diagnostics::{
    DiagnosticHighlightKind, DiagnosticSeverity, DiagnosticSource, EditorDiagnostic,
    LocalAnalysisContext, SymbolTypeResolver, analyze_local_diagnostics,
};
use kova_core::navigation::SourceLanguageKind;
use kova_jvm_index::{
    BytecodeScanOptions, DependencyArchiveIndex, JdkOnDemandIndex, JvmIndexSnapshot,
    JvmSourceOrigin, ParsedClassUnit, parse_class_bytes,
};
use kova_lsp_dap::lsp::{DiagnosticEntry, DiagnosticsStore, lsp_uri_to_path};
use kova_lsp_dap::manager::{JdtlsSessionManager, ProjectId, SessionEvent};
use kova_tools::js_tools::{
    JsLintDiagnostic, JsLintSeverity, is_js_tool_supported_path, lint_js_document,
};
use kova_ui::diagnostics::LspDiagnosticInput;
use kova_ui::{LocalAnalysisRequest, LocalAnalysisSink};
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc};

use crate::AppEvent;
use crate::hover_doc::HoverDocBackend;

/// Maximum supertype depth walked when looking for an inherited member.
const MAX_SUPER_DEPTH: usize = 8;
const JS_LINT_DEBOUNCE: Duration = Duration::from_millis(180);

#[derive(Clone, Default)]
struct JsLintScheduler {
    latest: Arc<Mutex<HashMap<PathBuf, u64>>>,
}

impl JsLintScheduler {
    fn schedule(
        &self,
        runtime: &Handle,
        events: mpsc::UnboundedSender<AppEvent>,
        request: LocalAnalysisRequest,
    ) {
        let filename = absolute_source_path(&request);
        let key = filename.clone();
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), request.request_id);
        let latest = Arc::clone(&self.latest);
        runtime.spawn(async move {
            tokio::time::sleep(JS_LINT_DEBOUNCE).await;
            if !is_latest_lint_request(&latest, &key, request.request_id) {
                return;
            }
            let raw = lint_js_document(
                request.project_root.as_deref(),
                &filename,
                &request.source_text,
            )
            .await;
            let diagnostics = js_lint_diagnostics_to_editor(&request.source_text, &raw);
            let is_current = {
                let mut requests = latest.lock().unwrap_or_else(PoisonError::into_inner);
                if requests.get(&key) == Some(&request.request_id) {
                    requests.remove(&key);
                    true
                } else {
                    false
                }
            };
            if is_current {
                drop(events.send(AppEvent::LocalDiagnostics {
                    request_id: request.request_id,
                    path: request.source_path,
                    revision: request.revision,
                    diagnostics,
                }));
            }
        });
    }
}

fn is_latest_lint_request(
    latest: &Mutex<HashMap<PathBuf, u64>>,
    path: &Path,
    request_id: u64,
) -> bool {
    latest
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path)
        == Some(&request_id)
}

fn absolute_source_path(request: &LocalAnalysisRequest) -> PathBuf {
    if request.source_path.is_absolute() {
        request.source_path.clone()
    } else if let Some(root) = request.project_root.as_deref() {
        root.join(&request.source_path)
    } else {
        std::env::current_dir()
            .unwrap_or_default()
            .join(&request.source_path)
    }
}

/// Converts normalized Biome/`ESLint` [`JsLintDiagnostic`] entries into [`EditorDiagnostic`]s
/// (`DiagnosticSource::LocalSemantic`) so they merge cleanly alongside TypeScript LSP diagnostics
/// (`DiagnosticSource::Lsp`) without overwriting each other (`KOVA-129`).
#[must_use]
pub fn js_lint_diagnostics_to_editor(
    source_text: &str,
    diagnostics: &[JsLintDiagnostic],
) -> Vec<EditorDiagnostic> {
    if diagnostics.is_empty() {
        return Vec::new();
    }
    let snapshot = Buffer::from_text(source_text).snapshot();
    diagnostics
        .iter()
        .map(|entry| {
            let (start, end) = if let Some(ref span) = entry.byte_range {
                (span.start, span.end)
            } else {
                let start = lint_byte_offset(&snapshot, entry.line, entry.column);
                let end_line = entry.end_line.unwrap_or(entry.line);
                let end_column = entry.end_column.unwrap_or(entry.column);
                let end = lint_byte_offset(&snapshot, end_line, end_column).max(start);
                (start, end)
            };
            let severity = match entry.severity {
                JsLintSeverity::Error => DiagnosticSeverity::Error,
                JsLintSeverity::Warning => DiagnosticSeverity::Warning,
                JsLintSeverity::Info => DiagnosticSeverity::Info,
            };
            EditorDiagnostic {
                range: lint_nonempty_range(source_text, start, end),
                line: entry.line,
                col: entry.column,
                severity,
                kind: DiagnosticHighlightKind::SyntaxOrType,
                source: DiagnosticSource::LocalSemantic,
                code: entry.rule_id.clone(),
                message: entry.message.clone(),
            }
        })
        .collect()
}

fn lint_byte_offset(
    snapshot: &kova_buffer::snapshot::BufferSnapshot,
    line: usize,
    column: usize,
) -> usize {
    let row = line
        .saturating_sub(1)
        .min(snapshot.len_lines().saturating_sub(1));
    snapshot
        .utf16_point_to_byte(Utf16Point::new(row, column.saturating_sub(1)))
        .unwrap_or_else(|_| {
            let end_column = snapshot.line_len_utf16(row).unwrap_or(0);
            snapshot
                .utf16_point_to_byte(Utf16Point::new(row, end_column))
                .unwrap_or(snapshot.len_bytes())
        })
}

fn lint_nonempty_range(source: &str, start: usize, end: usize) -> std::ops::Range<usize> {
    let start = start.min(source.len());
    let end = end.min(source.len()).max(start);
    if end > start {
        return start..end;
    }
    if let Some(character) = source.get(start..).and_then(|tail| tail.chars().next()) {
        return start..start + character.len_utf8();
    }
    if let Some((offset, character)) = source[..start].char_indices().next_back() {
        return offset..offset + character.len_utf8();
    }
    start..start
}

/// [`SymbolTypeResolver`] over the workspace index, JDK `.jmod`s and dependency `.jar`s.
///
/// Every query is conservative: a type or member that cannot be loaded yields "unknown"
/// (`None`), never "missing", so an unwarmed or absent index cannot produce false positives.
pub struct IndexSymbolResolver {
    jdk: Arc<JdkOnDemandIndex>,
    snapshot: Option<Arc<JvmIndexSnapshot>>,
    dependencies: Option<Arc<DependencyArchiveIndex>>,
    workspace_types: HashSet<String>,
    knows_workspace: bool,
}

impl std::fmt::Debug for IndexSymbolResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexSymbolResolver")
            .field("workspace_types", &self.workspace_types.len())
            .field("knows_workspace", &self.knows_workspace)
            .finish_non_exhaustive()
    }
}

impl IndexSymbolResolver {
    /// Creates a resolver over explicit indexes.
    ///
    /// `workspace_types` lists simple type names declared in the workspace (file stems of
    /// `.java` / `.kt` sources). `knows_workspace` must be `true` only when that list is
    /// complete for the analyzed file's language; unknown capitalized names are flagged only
    /// then.
    #[must_use]
    pub fn new(
        jdk: Arc<JdkOnDemandIndex>,
        snapshot: Option<Arc<JvmIndexSnapshot>>,
        dependencies: Option<Arc<DependencyArchiveIndex>>,
        workspace_types: HashSet<String>,
        knows_workspace: bool,
    ) -> Self {
        Self {
            jdk,
            snapshot,
            dependencies,
            workspace_types,
            knows_workspace,
        }
    }

    /// Builds a resolver for `request` from the shared Quick Documentation backend.
    ///
    /// Workspace types are taken from the project tree and open buffers. Only Java files get
    /// `knows_workspace = true` (and only when the JDK index lists types): Kotlin sources may
    /// declare several top-level types or type aliases per file, which file stems cannot see.
    #[must_use]
    pub fn for_request(backend: &HoverDocBackend, request: &LocalAnalysisRequest) -> Self {
        let jdk = backend.get_or_init_jdk();
        let dependencies = backend.dependency_index_for(request.project_root.as_deref());
        let workspace_types = workspace_type_names(request);
        let is_java =
            SourceLanguageKind::from_path(&request.source_path) == SourceLanguageKind::Java;
        let knows_workspace =
            is_java && !request.workspace_files.is_empty() && jdk.type_names().next().is_some();
        Self::new(
            jdk,
            backend.current_snapshot(),
            dependencies,
            workspace_types,
            knows_workspace,
        )
    }

    fn load_class(&self, fqcn: &str) -> Option<ParsedClassUnit> {
        if let Some(snapshot) = self.snapshot.as_ref()
            && let Some(ty) = snapshot
                .resolve_fqcn(fqcn)
                .or_else(|| snapshot.resolve_binary_name(fqcn))
        {
            return Some(ParsedClassUnit {
                ty: ty.clone(),
                members: snapshot.members_of(&ty.fqcn).to_vec(),
            });
        }
        if let Some(unit) = self.jdk.lookup_class(fqcn) {
            return Some(unit);
        }
        let located = self.dependencies.as_ref()?.locate_class_bytes(fqcn)?;
        let options = BytecodeScanOptions {
            include_members: true,
            include_private_members: false,
            include_package_private_classes: true,
            skip_anonymous_and_synthetic: true,
            ..BytecodeScanOptions::default()
        };
        let origin = JvmSourceOrigin::JarEntry {
            jar_path: located.archive_path.clone(),
            entry_name: located.entry_name.clone(),
        };
        parse_class_bytes(&located.bytes, origin, &options)
            .ok()
            .flatten()
    }

    fn member_in_hierarchy(&self, fqcn: &str, member: &str, depth: usize) -> Option<bool> {
        if depth > MAX_SUPER_DEPTH {
            return None;
        }
        let unit = self.load_class(fqcn)?;
        if unit.members.iter().any(|m| m.name == member) {
            return Some(true);
        }
        let mut supers: Vec<String> = unit.ty.interfaces.clone();
        if let Some(sup) = unit.ty.super_fqcn.clone() {
            supers.push(sup);
        } else if fqcn != "java.lang.Object" {
            supers.push("java.lang.Object".to_owned());
        }
        let mut all_loaded = true;
        for sup in supers.into_iter().filter(|sup| sup != fqcn) {
            match self.member_in_hierarchy(&sup, member, depth + 1) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => all_loaded = false,
            }
        }
        all_loaded.then_some(false)
    }
}

impl SymbolTypeResolver for IndexSymbolResolver {
    fn has_type(&self, fqcn: &str) -> bool {
        self.load_class(fqcn).is_some()
    }

    fn has_member_on_type(
        &self,
        owner_fqcn: &str,
        member_name: &str,
        _static_only: bool,
    ) -> Option<bool> {
        // `Outer.Inner` nested types are not members in the class file: never report them
        // missing.
        if member_name.starts_with(|c: char| c.is_ascii_uppercase()) {
            return self
                .has_type(&format!("{owner_fqcn}.{member_name}"))
                .then_some(true);
        }
        self.member_in_hierarchy(owner_fqcn, member_name, 0)
    }

    fn has_workspace_type(&self, _package_name: Option<&str>, simple_name: &str) -> bool {
        self.workspace_types.contains(simple_name)
    }

    fn knows_workspace_types(&self) -> bool {
        self.knows_workspace
    }
}

/// Simple type names declared in the workspace: stems of every `.java` / `.kt` / `.groovy` /
/// `.scala` file in the project tree and of open buffers.
#[must_use]
pub fn workspace_type_names(request: &LocalAnalysisRequest) -> HashSet<String> {
    request
        .workspace_files
        .iter()
        .chain(request.open_buffers.iter().map(|(path, _)| path))
        .filter(|path| {
            path.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e, "java" | "kt" | "groovy" | "scala"))
        })
        .filter_map(|path| path.file_stem().and_then(|s| s.to_str()).map(str::to_owned))
        .collect()
}

/// Runs local analysis for `request` against `resolver` (Java and Kotlin sources only; Gradle
/// `.kts` scripts are skipped because their DSL receivers are invisible to a lexical scan).
#[must_use]
pub fn run_local_analysis(
    request: &LocalAnalysisRequest,
    resolver: &dyn SymbolTypeResolver,
) -> Vec<EditorDiagnostic> {
    let language = SourceLanguageKind::from_path(&request.source_path);
    let is_script = request
        .source_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("kts"));
    if is_script
        || !matches!(
            language,
            SourceLanguageKind::Java | SourceLanguageKind::Kotlin
        )
    {
        return Vec::new();
    }
    let ctx = LocalAnalysisContext {
        language,
        ..LocalAnalysisContext::default()
    };
    analyze_local_diagnostics(&request.source_text, &ctx, resolver)
}

/// Creates the [`LocalAnalysisSink`] installed on [`kova_ui::WorkspaceShell`], sharing the JDK
/// and dependency indexes of `backend`; Dart and TypeScript documents are synchronized with the
/// shared standalone-language-server host.
#[must_use]
pub fn local_analysis_sink(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
    backend: HoverDocBackend,
) -> LocalAnalysisSink {
    local_analysis_sink_with_typescript(runtime, events, backend, None)
}

/// Creates the production analysis sink and synchronizes JavaScript/TypeScript documents with
/// the language server selected by [`kova_lsp_dap::lsp::LanguageServerKind`].
#[must_use]
pub fn local_analysis_sink_with_typescript(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
    backend: HoverDocBackend,
    typescript: Option<crate::typescript_lsp::TypeScriptLanguageService>,
) -> LocalAnalysisSink {
    let js_linter = JsLintScheduler::default();
    Arc::new(move |request: LocalAnalysisRequest| {
        let events = events.clone();
        let backend = backend.clone();
        let typescript = typescript.clone();
        let server_kind = kova_lsp_dap::lsp::LanguageServerKind::for_path(&request.source_path);
        let is_js_tool_file = is_js_tool_supported_path(&request.source_path);
        if is_js_tool_file {
            js_linter.schedule(&runtime, events.clone(), request.clone());
        }
        runtime.spawn(async move {
            if let Some(service) = typescript
                && server_kind.is_some()
            {
                drop(
                    service
                        .synchronize(
                            request.project_root.as_deref(),
                            &request.source_path,
                            &request.source_text,
                            &request.open_buffers,
                        )
                        .await,
                );
                return;
            }
            if is_js_tool_file {
                return;
            }
            let result = tokio::task::spawn_blocking(move || {
                let resolver = IndexSymbolResolver::for_request(&backend, &request);
                let diagnostics = run_local_analysis(&request, &resolver);
                (request, diagnostics)
            })
            .await;
            if let Ok((request, diagnostics)) = result {
                drop(events.send(AppEvent::LocalDiagnostics {
                    request_id: request.request_id,
                    path: request.source_path,
                    revision: request.revision,
                    diagnostics,
                }));
            }
        });
    })
}

/// Converts `jdt.ls` diagnostic entries into the UI's UTF-16 input form (`Hint` becomes
/// `Info`).
#[must_use]
pub fn lsp_entries_to_inputs(entries: &[DiagnosticEntry]) -> Vec<LspDiagnosticInput> {
    entries
        .iter()
        .map(|entry| LspDiagnosticInput {
            range: Utf16Range {
                start: entry.range.start,
                end: entry.range.end,
            },
            severity: match entry.severity {
                kova_lsp_dap::lsp::DiagnosticSeverity::Error => DiagnosticSeverity::Error,
                kova_lsp_dap::lsp::DiagnosticSeverity::Warning => DiagnosticSeverity::Warning,
                kova_lsp_dap::lsp::DiagnosticSeverity::Information
                | kova_lsp_dap::lsp::DiagnosticSeverity::Hint => DiagnosticSeverity::Info,
            },
            code: entry.code.clone(),
            message: entry.message.clone(),
        })
        .collect()
}

/// Forwards every [`SessionEvent::DiagnosticsUpdated`] from `events_rx` as an
/// [`AppEvent::LspDiagnostics`] read from the project's store (`lookup`). Returns when the
/// session channel or the app channel closes.
pub async fn forward_session_diagnostics<F>(
    mut events_rx: broadcast::Receiver<SessionEvent>,
    lookup: F,
    events: mpsc::UnboundedSender<AppEvent>,
) where
    F: Fn(&ProjectId) -> Option<Arc<DiagnosticsStore>> + Send,
{
    loop {
        match events_rx.recv().await {
            Ok(SessionEvent::DiagnosticsUpdated {
                project_id, uri, ..
            }) => {
                let Some(store) = lookup(&project_id) else {
                    continue;
                };
                let Some(path) = uri_to_path(&uri) else {
                    continue;
                };
                let (version, entries) = store.diagnostics_and_version_for_uri(&uri);
                let sent = events.send(AppEvent::LspDiagnostics {
                    path,
                    version,
                    diagnostics: lsp_entries_to_inputs(&entries),
                });
                if sent.is_err() {
                    return;
                }
            }
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Spawns [`forward_session_diagnostics`] for `manager` on `runtime`.
#[must_use = "dropping the handle detaches the bridge task"]
pub fn spawn_session_diagnostics_bridge(
    runtime: &Handle,
    manager: &JdtlsSessionManager,
    events: mpsc::UnboundedSender<AppEvent>,
) -> tokio::task::JoinHandle<()> {
    let rx = manager.subscribe_events();
    let manager = manager.clone();
    runtime.spawn(forward_session_diagnostics(
        rx,
        move |id| manager.diagnostics(id).ok(),
        events,
    ))
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    uri.parse::<lsp_types::Uri>()
        .ok()
        .and_then(|u| lsp_uri_to_path(&u))
}

/// Routes [`AppEvent::LocalDiagnostics`] / [`AppEvent::LspDiagnostics`] to the shell; other
/// events are ignored.
pub fn apply_diagnostics_event(
    shell: &mut kova_ui::WorkspaceShell,
    event: AppEvent,
    cx: &mut gpui::Context<'_, kova_ui::WorkspaceShell>,
) {
    match event {
        AppEvent::LocalDiagnostics {
            request_id,
            path,
            revision,
            diagnostics,
        } => shell.apply_local_diagnostics(request_id, &path, revision, diagnostics, cx),
        AppEvent::LspDiagnostics {
            path,
            version,
            diagnostics,
        } => shell.set_lsp_diagnostics(&path, version, diagnostics, cx),
        _ => {}
    }
}

/// Returns `true` when `path` is a JVM source handled by local analysis.
#[must_use]
pub fn is_local_analysis_source(path: &Path) -> bool {
    matches!(
        SourceLanguageKind::from_path(path),
        SourceLanguageKind::Java | SourceLanguageKind::Kotlin
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used, reason = "test fixtures")]

    use kova_buffer::Utf16Point;
    use kova_core::diagnostics::DiagnosticSource;
    use kova_lsp_dap::lsp::DiagnosticsStore;

    use super::*;
    use crate::hover_doc::tests::{build_class_bytes, write_jmod};

    fn request(source: &str, path: &str, workspace: &[&str]) -> LocalAnalysisRequest {
        LocalAnalysisRequest {
            request_id: 1,
            project_root: None,
            source_path: PathBuf::from(path),
            revision: 1,
            source_text: source.to_owned(),
            open_buffers: Vec::new(),
            workspace_files: workspace.iter().map(PathBuf::from).collect(),
        }
    }

    fn mock_jdk(root: &Path) -> Arc<JdkOnDemandIndex> {
        let objects = build_class_bytes(
            "java/util/Objects",
            "java/lang/Object",
            0x0031,
            None,
            &[
                (
                    "requireNonNull",
                    "(Ljava/lang/Object;)Ljava/lang/Object;",
                    0x0009,
                ),
                (
                    "compare",
                    "(Ljava/lang/Object;Ljava/lang/Object;Ljava/util/Comparator;)I",
                    0x0009,
                ),
            ],
            &[],
        );
        let object = build_class_bytes(
            "java/lang/Object",
            "java/lang/Object",
            0x0021,
            None,
            &[("toString", "()Ljava/lang/String;", 0x0001)],
            &[],
        );
        write_jmod(
            &root.join("jdk/jmods/java.base.jmod"),
            &[
                ("classes/java/util/Objects.class", &objects),
                ("classes/java/lang/Object.class", &object),
            ],
        );
        Arc::new(JdkOnDemandIndex::from_jdk_home(&root.join("jdk")))
    }

    const SOURCE: &str = "\
package dev.kova.demo;
import java.util.Objects;
import java.util.Map;

class Demo {
    void f(String s, Map.Entry<String, String> e) {
        Objects.requireNonNull(s);
        Objects.compare(s, s, null);
        Objects.missingCall();
        String bad = nonNull;
        OrderService svc = null;
        UnknownType t = null;
    }
}
";

    #[test]
    fn eslint_json_maps_rule_severity_and_utf16_range() {
        let source = "const rocket = '🚀';\nconsole.log(rocket);\n";
        let json = br#"[{"messages":[{"ruleId":"no-console","severity":2,"message":"Unexpected console statement.","line":2,"column":1,"endLine":2,"endColumn":12}]}]"#;
        let parsed = kova_tools::js_tools::parse_eslint_json(json);
        let diagnostics = js_lint_diagnostics_to_editor(source, &parsed);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].range,
            source.find("console.log").expect("token")
                ..source.find("console.log").expect("token") + "console.log".len()
        );
        assert_eq!(diagnostics[0].line, 2);
        assert_eq!(diagnostics[0].col, 1);
        assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Error);
        assert_eq!(diagnostics[0].source, DiagnosticSource::LocalSemantic);
        assert_eq!(diagnostics[0].code.as_deref(), Some("no-console"));
        assert_eq!(diagnostics[0].message, "Unexpected console statement.");
    }

    #[test]
    fn biome_json_maps_byte_span_and_merges_with_typescript_lsp_diagnostics() {
        let source = "const rocket = '🚀';\ndebugger;\nconst n: number = 'bad';\n";
        let start = source.find("debugger").expect("debugger");
        let end = start + "debugger".len();
        let json = format!(
            r#"{{"diagnostics":[{{"category":"lint/suspicious/noDebugger","severity":"warning","description":"Unexpected debugger.","location":{{"span":[{start},{end}]}},"tags":["fixable"]}}]}}"#
        );
        let parsed = kova_tools::js_tools::parse_biome_json(source, json.as_bytes());
        let lint_diags = js_lint_diagnostics_to_editor(source, &parsed);
        assert_eq!(lint_diags.len(), 1);
        assert_eq!(lint_diags[0].range, start..end);
        assert_eq!(lint_diags[0].source, DiagnosticSource::LocalSemantic);
        assert_eq!(
            lint_diags[0].code.as_deref(),
            Some("lint/suspicious/noDebugger")
        );

        let mut state = kova_ui::diagnostics::DocumentDiagnosticsState {
            local_semantic: lint_diags,
            lsp: vec![LspDiagnosticInput {
                range: Utf16Range::new(Utf16Point::new(2, 6), Utf16Point::new(2, 7)),
                severity: DiagnosticSeverity::Error,
                code: Some("2322".to_owned()),
                message: "Type 'string' is not assignable to type 'number'.".to_owned(),
            }],
            ..Default::default()
        };
        let merged = state.merged(source);
        assert_eq!(
            merged.len(),
            2,
            "Biome and TypeScript LSP diagnostics must coexist: {merged:?}"
        );
        assert!(
            merged
                .iter()
                .any(|d| d.source == DiagnosticSource::LocalSemantic)
        );
        assert!(merged.iter().any(|d| d.source == DiagnosticSource::Lsp));
        state.local_semantic.clear();
        assert_eq!(state.merged(source).len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn eslint_runs_project_binary_with_stdin_and_parses_exit_one_output() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join("eslint.config.js"), "export default [];").expect("eslint config");
        let bin = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin).expect("bin directory");
        let executable = bin.join("eslint");
        std::fs::write(
            &executable,
            "#!/bin/sh\n[ \"$#\" -eq 5 ] || exit 8\n[ \"$1\" = \"--format\" ] || exit 9\n[ \"$2\" = \"json\" ] || exit 10\n[ \"$3\" = \"--stdin\" ] || exit 11\n[ \"$4\" = \"--stdin-filename\" ] || exit 12\ncase \"$5\" in */src/file.js) ;; *) exit 13 ;; esac\ninput=$(cat)\n[ \"$input\" = \"const value = 1;\" ] || exit 14\nprintf '%s\\n' '[{\"messages\":[{\"ruleId\":\"no-unused-vars\",\"severity\":1,\"message\":\"value is unused\",\"line\":1,\"column\":7,\"endLine\":1,\"endColumn\":12}]}]'\nexit 1\n",
        )
        .expect("fake eslint script");
        let mut permissions = std::fs::metadata(&executable)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&executable, permissions).expect("make executable");

        let filename = root.join("src/file.js");
        let raw = lint_js_document(Some(root), &filename, "const value = 1;").await;
        let diagnostics = js_lint_diagnostics_to_editor("const value = 1;", &raw);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].range, 6..11);
        assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Warning);
        assert_eq!(diagnostics[0].code.as_deref(), Some("no-unused-vars"));
        assert_eq!(diagnostics[0].message, "value is unused");
    }

    #[tokio::test]
    async fn missing_eslint_returns_empty_local_results() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = lint_js_document(
            Some(dir.path()),
            &dir.path().join("file.js"),
            "const value = 1;",
        )
        .await;
        assert_eq!(
            js_lint_diagnostics_to_editor("const value = 1;", &raw),
            Vec::new()
        );
    }

    #[test]
    fn jdk_index_resolves_valid_calls_and_flags_unknown_symbols_without_jdtls() {
        let dir = tempfile::tempdir().expect("tempdir");
        let jdk = mock_jdk(dir.path());
        let req = request(
            SOURCE,
            "src/main/java/dev/kova/demo/Demo.java",
            &[
                "src/main/java/dev/kova/demo/Demo.java",
                "src/main/java/dev/kova/demo/OrderService.java",
            ],
        );
        let resolver = IndexSymbolResolver::new(jdk, None, None, workspace_type_names(&req), true);
        let diags = run_local_analysis(&req, &resolver);
        let flagged: Vec<&str> = diags.iter().map(|d| &SOURCE[d.range.clone()]).collect();
        assert!(flagged.contains(&"nonNull"), "{flagged:?}");
        assert!(flagged.contains(&"missingCall"), "{flagged:?}");
        assert!(flagged.contains(&"UnknownType"), "{flagged:?}");
        assert!(!flagged.contains(&"requireNonNull"), "{flagged:?}");
        assert!(!flagged.contains(&"compare"), "{flagged:?}");
        assert!(!flagged.contains(&"OrderService"), "{flagged:?}");
        assert!(!flagged.contains(&"Entry"), "{flagged:?}");
        assert!(
            diags
                .iter()
                .all(|d| d.source == DiagnosticSource::LocalSemantic)
        );
    }

    #[test]
    fn empty_indexes_never_flag_types_or_members() {
        let req = request(SOURCE, "Demo.java", &[]);
        let resolver = IndexSymbolResolver::new(
            Arc::new(JdkOnDemandIndex::empty()),
            None,
            None,
            HashSet::new(),
            false,
        );
        let diags = run_local_analysis(&req, &resolver);
        let flagged: Vec<&str> = diags.iter().map(|d| &SOURCE[d.range.clone()]).collect();
        assert_eq!(flagged, vec!["nonNull"]);
        assert_eq!(
            resolver.has_member_on_type("java.util.Objects", "x", true),
            None
        );
    }

    #[test]
    fn gradle_scripts_and_other_languages_are_skipped() {
        let resolver = IndexSymbolResolver::new(
            Arc::new(JdkOnDemandIndex::empty()),
            None,
            None,
            HashSet::new(),
            false,
        );
        let script = request("val x = nonNull\n", "build.gradle.kts", &[]);
        assert_eq!(run_local_analysis(&script, &resolver), Vec::new());
        let rust = request("fn main() { nonNull }\n", "main.rs", &[]);
        assert_eq!(run_local_analysis(&rust, &resolver), Vec::new());
    }

    #[test]
    fn session_diagnostics_are_forwarded_as_app_events() {
        let runtime = crate::build_io_runtime().expect("runtime");
        runtime.block_on(async {
            let store = Arc::new(DiagnosticsStore::default());
            let uri = "file:///tmp/kova/Demo.java";
            assert!(
                store.apply_publish_diagnostics(lsp_types::PublishDiagnosticsParams {
                    uri: uri.parse().expect("uri"),
                    version: Some(3),
                    diagnostics: vec![lsp_types::Diagnostic {
                        range: lsp_types::Range {
                            start: lsp_types::Position {
                                line: 1,
                                character: 4
                            },
                            end: lsp_types::Position {
                                line: 1,
                                character: 11
                            },
                        },
                        severity: Some(lsp_types::DiagnosticSeverity::ERROR),
                        message: "nonNull cannot be resolved".to_owned(),
                        ..lsp_types::Diagnostic::default()
                    }],
                })
            );
            let (session_tx, session_rx) = broadcast::channel(8);
            let (app_tx, mut app_rx) = mpsc::unbounded_channel();
            let lookup_store = Arc::clone(&store);
            let task = tokio::spawn(forward_session_diagnostics(
                session_rx,
                move |_| Some(Arc::clone(&lookup_store)),
                app_tx,
            ));
            session_tx
                .send(SessionEvent::DiagnosticsUpdated {
                    project_id: ProjectId::new("p"),
                    uri: uri.to_owned(),
                    version: Some(3),
                })
                .expect("send");
            let event = app_rx.recv().await.expect("event");
            let AppEvent::LspDiagnostics {
                path,
                version,
                diagnostics,
            } = event
            else {
                panic!("unexpected event");
            };
            assert_eq!(path, PathBuf::from("/tmp/kova/Demo.java"));
            assert_eq!(version, Some(3));
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Error);
            assert_eq!(diagnostics[0].range.start, Utf16Point { row: 1, column: 4 });
            drop(session_tx);
            task.await.expect("join");
        });
    }
}
