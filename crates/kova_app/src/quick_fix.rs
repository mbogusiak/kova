//! Host side of Quick Fix (`Alt+Enter` / `Option+Enter`, `KOVA-081`):
//!
//! - **Level 1 (`< 15 ms`):** [`QuickFixResolver`] over the active buffer plus static-method and
//!   type candidates from the workspace [`JvmIndexSnapshot`], [`JdkOnDemandIndex`] (`.jmod` /
//!   `rt.jar`), and warm dependency `.jar`s ([`DependencyArchiveIndex`]).
//! - **Level 2 (`jdt.ls`):** asynchronous `textDocument/codeAction`, merged into the open popup
//!   without duplicating imports Level 1 already offers. Lazy actions (no inline edit, or a
//!   command) are executed on acceptance via `apply_code_action`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use kova_buffer::{Buffer, BufferSnapshot, Utf16Range};
use kova_config::KovaPaths;
use kova_core::completion::CompletionTextEdit;
use kova_core::navigation::SourceLanguageKind;
use kova_core::quick_fix::{
    QuickFixCandidate, QuickFixItem, QuickFixKind, QuickFixResolver, extract_quick_fix_context,
};
use kova_jvm_index::{
    DependencyArchiveConfig, DependencyArchiveIndex, JdkOnDemandIndex, JvmIndexSnapshot,
    StaticMethodHit, static_method_owner_priority,
};
use kova_lsp_dap::lsp::{
    CodeActionChoice, JdtlsClient, LanguageServerClient, LanguageServerKind, LspLifecycleState,
    NormalizedWorkspaceEdit, apply_code_action, code_actions, path_to_lsp_uri,
};
use kova_toolchain::{JdkDiscoveryRoots, discover_jdks};
use kova_tools::js_tools::{JsFixResult, fix_js_document, is_js_tool_supported_path};
use kova_ui::{
    QuickFixExecuteOutcome, QuickFixExecuteRequest, QuickFixExecuteSink, QuickFixOutcome,
    QuickFixRequest, QuickFixSink,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::AppEvent;
use crate::definition::utf16_point_at_byte;

/// Timeout applied to asynchronous Level-2 `textDocument/codeAction` queries (`KOVA-081`).
const LSP_CODE_ACTION_TIMEOUT: Duration = Duration::from_millis(800);
/// Timeout applied to executing a lazy LSP code action (`KOVA-081`).
const LSP_APPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum static-method candidates collected per source (JDK, dependencies).
const MAX_STATIC_CANDIDATES: usize = 8;
/// Maximum type candidates collected per source (JDK, dependencies).
const MAX_TYPE_CANDIDATES: usize = 8;
/// Number of most recent requests whose LSP code actions are kept for lazy execution.
const MAX_CACHED_REQUESTS: usize = 4;

/// Host backend for Quick Fix: on-demand JDK index, optional workspace snapshot, dependency
/// `.jar`s, optional [`JdtlsClient`], and the cache of Level-2 LSP code actions.
#[derive(Clone, Default)]
pub struct QuickFixBackend {
    jdk_index: Arc<OnceLock<Arc<JdkOnDemandIndex>>>,
    workspace_snapshot: Arc<Mutex<Option<Arc<JvmIndexSnapshot>>>>,
    lsp_client: Arc<Mutex<Option<Arc<JdtlsClient>>>>,
    dependencies: DependencySource,
    lsp_choices: Arc<Mutex<LspChoiceCache>>,
}

#[derive(Clone, Default)]
enum DependencySource {
    #[default]
    HostEnv,
    Disabled,
    Explicit(Arc<DependencyArchiveIndex>),
}

#[derive(Default)]
struct LspChoiceCache {
    order: Vec<u64>,
    choices: HashMap<u64, (Vec<CodeActionChoice>, Option<Arc<LanguageServerClient>>)>,
}

impl LspChoiceCache {
    fn insert(
        &mut self,
        request_id: u64,
        choices: Vec<CodeActionChoice>,
        client: Option<Arc<LanguageServerClient>>,
    ) {
        self.order.retain(|id| *id != request_id);
        self.order.push(request_id);
        self.choices.insert(request_id, (choices, client));
        while self.order.len() > MAX_CACHED_REQUESTS {
            let evicted = self.order.remove(0);
            self.choices.remove(&evicted);
        }
    }

    fn get(
        &self,
        request_id: u64,
        index: usize,
    ) -> Option<(CodeActionChoice, Option<Arc<LanguageServerClient>>)> {
        let (choices, client) = self.choices.get(&request_id)?;
        Some((choices.get(index)?.clone(), client.as_ref().map(Arc::clone)))
    }
}

static HOST_QUICK_FIX_DEP_INDEXES: OnceLock<
    Mutex<HashMap<Option<PathBuf>, Arc<DependencyArchiveIndex>>>,
> = OnceLock::new();

impl std::fmt::Debug for QuickFixBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuickFixBackend").finish_non_exhaustive()
    }
}

impl QuickFixBackend {
    /// Creates a lazy Quick Fix backend that discovers local JDKs on first use.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a backend with an explicit [`JdkOnDemandIndex`] and no dependency `.jar`s (for
    /// isolated tests or custom JDK paths).
    #[must_use]
    pub fn with_jdk_index(jdk: Arc<JdkOnDemandIndex>) -> Self {
        let lock = OnceLock::new();
        drop(lock.set(jdk));
        Self {
            jdk_index: Arc::new(lock),
            dependencies: DependencySource::Disabled,
            ..Self::default()
        }
    }

    /// Uses `index` for dependency `.jar` static-method and type lookups.
    #[must_use]
    pub fn with_dependency_index(mut self, index: Arc<DependencyArchiveIndex>) -> Self {
        self.dependencies = DependencySource::Explicit(index);
        self
    }

    /// Attaches an active [`JdtlsClient`] for asynchronous Level-2 Java code actions.
    pub fn attach_lsp_client(&self, client: Arc<JdtlsClient>) {
        *self
            .lsp_client
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(client);
    }

    /// Attaches a workspace [`JvmIndexSnapshot`] consulted for project static methods.
    pub fn attach_snapshot(&self, snapshot: Arc<JvmIndexSnapshot>) {
        *self
            .workspace_snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(snapshot);
    }

    fn current_lsp(&self) -> Option<Arc<JdtlsClient>> {
        self.lsp_client
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn current_snapshot(&self) -> Option<Arc<JvmIndexSnapshot>> {
        self.workspace_snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn cache_choices(
        &self,
        request_id: u64,
        choices: Vec<CodeActionChoice>,
        client: Arc<LanguageServerClient>,
    ) {
        self.lsp_choices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(request_id, choices, Some(client));
    }

    fn cached_choice(
        &self,
        request_id: u64,
        index: usize,
    ) -> Option<(CodeActionChoice, Option<Arc<LanguageServerClient>>)> {
        self.lsp_choices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(request_id, index)
    }

    fn get_or_init_jdk(&self) -> Arc<JdkOnDemandIndex> {
        Arc::clone(self.jdk_index.get_or_init(|| {
            let discovered = KovaPaths::resolve()
                .ok()
                .map(|paths| discover_jdks(&JdkDiscoveryRoots::from_env_and_paths(&paths)));
            if let Some(jdks) = discovered
                && let Some(jdk) = jdks
                    .iter()
                    .find(|j| j.jmods_dir.is_some())
                    .or_else(|| jdks.first())
            {
                return Arc::new(JdkOnDemandIndex::from_jdk_home(&jdk.home_dir));
            }
            Arc::new(JdkOnDemandIndex::empty())
        }))
    }

    fn dependency_index_for(
        &self,
        project_root: Option<&Path>,
    ) -> Option<Arc<DependencyArchiveIndex>> {
        match &self.dependencies {
            DependencySource::Disabled => None,
            DependencySource::Explicit(index) => Some(Arc::clone(index)),
            DependencySource::HostEnv => {
                let map = HOST_QUICK_FIX_DEP_INDEXES.get_or_init(|| Mutex::new(HashMap::new()));
                let key = project_root.map(Path::to_path_buf);
                let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(existing) = guard.get(&key) {
                    return Some(Arc::clone(existing));
                }
                let created = Arc::new(DependencyArchiveIndex::new(
                    DependencyArchiveConfig::from_host_env(key.clone()),
                ));
                guard.insert(key, Arc::clone(&created));
                drop(guard);
                let warm = Arc::clone(&created);
                drop(
                    std::thread::Builder::new()
                        .name("kova-quickfix-deps".to_owned())
                        .spawn(move || {
                            warm.warm();
                            let _ = warm.type_names().len();
                        }),
                );
                Some(created)
            }
        }
    }
}

/// Creates the default [`QuickFixSink`] and [`QuickFixExecuteSink`] installed on
/// [`kova_ui::WorkspaceShell`], sharing one [`QuickFixBackend`].
#[must_use]
pub fn quick_fix_sinks(
    runtime: &Handle,
    events: &mpsc::UnboundedSender<AppEvent>,
    language_service: crate::typescript_lsp::TypeScriptLanguageService,
) -> (QuickFixSink, QuickFixExecuteSink) {
    let backend = QuickFixBackend::new();
    (
        quick_fix_sink_with_language_service(
            runtime.clone(),
            events.clone(),
            backend.clone(),
            language_service,
        ),
        quick_fix_execute_sink_with_backend(runtime.clone(), events.clone(), backend),
    )
}

/// Creates a [`QuickFixSink`] backed by an explicit [`QuickFixBackend`].
#[must_use]
pub fn quick_fix_sink_with_backend(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
    backend: QuickFixBackend,
) -> QuickFixSink {
    Arc::new(move |request: QuickFixRequest| {
        let events = events.clone();
        let backend = backend.clone();
        runtime.spawn(async move {
            resolve_and_emit(request, backend, events, None).await;
        });
    })
}

fn quick_fix_sink_with_language_service(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
    backend: QuickFixBackend,
    language_service: crate::typescript_lsp::TypeScriptLanguageService,
) -> QuickFixSink {
    Arc::new(move |request| {
        let events = events.clone();
        let backend = backend.clone();
        let language_service = language_service.clone();
        runtime.spawn(async move {
            resolve_and_emit(request, backend, events, Some(language_service)).await;
        });
    })
}

/// Creates a [`QuickFixExecuteSink`] that runs cached lazy LSP code actions.
#[must_use]
pub fn quick_fix_execute_sink_with_backend(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
    backend: QuickFixBackend,
) -> QuickFixExecuteSink {
    Arc::new(move |request: QuickFixExecuteRequest| {
        let events = events.clone();
        let backend = backend.clone();
        runtime.spawn(async move {
            let outcome = execute_lsp_action(&request, &backend).await;
            drop(events.send(AppEvent::QuickFixExecuted { outcome }));
        });
    })
}

async fn resolve_and_emit(
    request: QuickFixRequest,
    backend: QuickFixBackend,
    events: mpsc::UnboundedSender<AppEvent>,
    language_service: Option<crate::typescript_lsp::TypeScriptLanguageService>,
) {
    let request_id = request.request_id;
    let language = SourceLanguageKind::from_path(&request.source_path);
    let is_js_tool_file = is_js_tool_supported_path(&request.source_path);
    if let Some(LanguageServerKind::Dart | LanguageServerKind::TypeScript) =
        LanguageServerKind::for_path(&request.source_path)
    {
        if let Some(service) = language_service {
            resolve_lsp_quickfix(request, backend, events, service).await;
            return;
        }
    }
    if is_js_tool_file {
        resolve_js_tool_quickfix(request, events).await;
        return;
    }
    let lsp_client = (language == SourceLanguageKind::Java)
        .then(|| backend.current_lsp())
        .flatten()
        .filter(|client| {
            matches!(
                client.state(),
                LspLifecycleState::Ready | LspLifecycleState::IndexingProject
            )
        });
    let has_lsp = lsp_client.is_some();

    let req_clone = request.clone();
    let backend_clone = backend.clone();
    let offline =
        tokio::task::spawn_blocking(move || resolve_level1(&req_clone, &backend_clone)).await;
    let Ok((level1, snapshot, symbol_range)) = offline else {
        drop(events.send(AppEvent::QuickFixResolved {
            request_id,
            outcome: QuickFixOutcome::Empty { is_final: true },
        }));
        return;
    };

    let anchor_byte = request.cursor_byte;
    let level1_outcome = if level1.is_empty() {
        QuickFixOutcome::Empty { is_final: !has_lsp }
    } else {
        QuickFixOutcome::Ready {
            anchor_byte,
            items: level1.clone(),
            is_final: !has_lsp,
        }
    };
    drop(events.send(AppEvent::QuickFixResolved {
        request_id,
        outcome: level1_outcome,
    }));

    let Some(client) = lsp_client else {
        return;
    };
    let abs_source = absolute_source(request.project_root.as_deref(), &request.source_path);
    let lsp_items = match path_to_lsp_uri(&abs_source) {
        Ok(uri) => {
            let start = utf16_point_at_byte(&snapshot, symbol_range.0);
            let end = utf16_point_at_byte(&snapshot, symbol_range.1);
            let range = Utf16Range::new(start, end);
            match tokio::time::timeout(
                LSP_CODE_ACTION_TIMEOUT,
                code_actions(&client, client.diagnostics(), uri.as_str(), range),
            )
            .await
            {
                Ok(Ok(choices)) => {
                    let items = lsp_choices_to_items(&choices, &abs_source, &level1);
                    backend.cache_choices(request_id, choices, Arc::clone(&client));
                    items
                }
                _ => Vec::new(),
            }
        }
        Err(_) => Vec::new(),
    };
    let outcome = if lsp_items.is_empty() {
        QuickFixOutcome::Empty { is_final: true }
    } else {
        QuickFixOutcome::Ready {
            anchor_byte,
            items: lsp_items,
            is_final: true,
        }
    };
    drop(events.send(AppEvent::QuickFixResolved {
        request_id,
        outcome,
    }));
}

async fn resolve_js_tool_quickfix(
    request: QuickFixRequest,
    events: mpsc::UnboundedSender<AppEvent>,
) {
    let request_id = request.request_id;
    let abs_source = absolute_source(request.project_root.as_deref(), &request.source_path);
    let snapshot = Buffer::from_text(&request.source_text).snapshot();
    let cursor = request.cursor_byte.min(snapshot.len_bytes());
    let items = fix_js_document(
        request.project_root.as_deref(),
        &abs_source,
        &request.source_text,
    )
    .await
    .map(|fix| vec![js_fix_result_to_quick_fix_item(&snapshot, &fix)])
    .unwrap_or_default();
    let outcome = if items.is_empty() {
        QuickFixOutcome::Empty { is_final: true }
    } else {
        QuickFixOutcome::Ready {
            anchor_byte: cursor,
            items,
            is_final: true,
        }
    };
    drop(events.send(AppEvent::QuickFixResolved {
        request_id,
        outcome,
    }));
}

/// Converts a Biome/`ESLint` auto-fix result into an inline full-document [`QuickFixItem`]
/// (`KOVA-129`).
#[must_use]
pub fn js_fix_result_to_quick_fix_item(
    snapshot: &BufferSnapshot,
    fix: &JsFixResult,
) -> QuickFixItem {
    let end = utf16_point_at_byte(snapshot, snapshot.len_bytes());
    QuickFixItem {
        id: format!("js_fix:{}", fix.tool.binary_name()),
        kind: QuickFixKind::LspCodeAction,
        title: format!("Fix auto-fixable problems with {}", fix.tool.display_name()),
        detail: Some(format!("quickfix.{}", fix.tool.binary_name())),
        fqcn: None,
        edits: vec![CompletionTextEdit {
            start_utf16_line: 0,
            start_utf16_col: 0,
            end_utf16_line: end.row,
            end_utf16_col: end.column,
            new_text: fix.fixed_text.clone(),
        }],
        preview: None,
        is_secondary: false,
        shows_lightbulb: true,
        lsp_action_index: None,
    }
}

async fn resolve_lsp_quickfix(
    request: QuickFixRequest,
    backend: QuickFixBackend,
    events: mpsc::UnboundedSender<AppEvent>,
    language_service: crate::typescript_lsp::TypeScriptLanguageService,
) {
    let request_id = request.request_id;
    let abs_source = absolute_source(request.project_root.as_deref(), &request.source_path);
    let snapshot = Buffer::from_text(&request.source_text).snapshot();
    let cursor = request.cursor_byte.min(snapshot.len_bytes());
    drop(events.send(AppEvent::QuickFixResolved {
        request_id,
        outcome: QuickFixOutcome::Empty { is_final: false },
    }));

    let is_js_tool_file = is_js_tool_supported_path(&request.source_path);
    let js_fix_fut = async {
        if is_js_tool_file {
            fix_js_document(
                request.project_root.as_deref(),
                &abs_source,
                &request.source_text,
            )
            .await
        } else {
            None
        }
    };

    let lsp_fut = async {
        let client = language_service
            .synchronize(
                request.project_root.as_deref(),
                &request.source_path,
                &request.source_text,
                &request.open_buffers,
            )
            .await
            .ok()?;
        let uri = path_to_lsp_uri(&abs_source).ok()?;
        let point = utf16_point_at_byte(&snapshot, cursor);
        let range = Utf16Range::new(point, point);
        let choices = tokio::time::timeout(
            LSP_CODE_ACTION_TIMEOUT,
            code_actions(&client, client.diagnostics(), uri.as_str(), range),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
        let items = lsp_choices_to_items(&choices, &abs_source, &[]);
        backend.cache_choices(request_id, choices, Arc::clone(&client));
        Some(items)
    };

    let (lsp_items, js_fix) = tokio::join!(lsp_fut, js_fix_fut);
    let mut items = lsp_items.unwrap_or_default();
    if let Some(fix) = js_fix {
        items.push(js_fix_result_to_quick_fix_item(&snapshot, &fix));
    }
    let outcome = if items.is_empty() {
        QuickFixOutcome::Empty { is_final: true }
    } else {
        QuickFixOutcome::Ready {
            anchor_byte: cursor,
            items,
            is_final: true,
        }
    };
    drop(events.send(AppEvent::QuickFixResolved {
        request_id,
        outcome,
    }));
}

/// Level-1 resolution: returns the items, the buffer snapshot, and the symbol byte range used as
/// the LSP code-action range.
fn resolve_level1(
    request: &QuickFixRequest,
    backend: &QuickFixBackend,
) -> (Vec<QuickFixItem>, BufferSnapshot, (usize, usize)) {
    let snapshot = Buffer::from_text(&request.source_text).snapshot();
    let cursor = request.cursor_byte.min(snapshot.len_bytes());
    let Some(ctx) = extract_quick_fix_context(&snapshot, &request.source_path, cursor) else {
        return (Vec::new(), snapshot, (cursor, cursor));
    };
    let jdk = backend.get_or_init_jdk();
    let deps = backend.dependency_index_for(request.project_root.as_deref());
    let workspace = backend.current_snapshot();
    let candidates = collect_candidates(
        &ctx.symbol,
        ctx.is_unqualified_call,
        ctx.is_type_like,
        &jdk,
        deps.as_deref(),
        workspace.as_deref(),
    );
    let items = QuickFixResolver::resolve(
        &snapshot,
        &request.source_path,
        cursor,
        &candidates,
        &request.open_buffers,
        &request.workspace_files,
    );
    (
        items,
        snapshot,
        (ctx.symbol_range.start, ctx.symbol_range.end),
    )
}

/// Collects static-method and type [`QuickFixCandidate`]s for `symbol` from the workspace
/// snapshot, the JDK index, and warm dependency `.jar`s (cold archives are skipped so Level 1
/// never blocks on a central-directory scan).
#[must_use]
pub fn collect_candidates(
    symbol: &str,
    is_call: bool,
    is_type_like: bool,
    jdk: &JdkOnDemandIndex,
    deps: Option<&DependencyArchiveIndex>,
    workspace: Option<&JvmIndexSnapshot>,
) -> Vec<QuickFixCandidate> {
    let mut out = Vec::new();
    if symbol.is_empty() {
        return out;
    }
    let warm_deps = deps.filter(|d| d.is_warm());
    if is_call {
        let mut seen: HashSet<String> = HashSet::new();
        let mut hits: Vec<StaticMethodHit> =
            jdk.find_static_methods(symbol, workspace, MAX_STATIC_CANDIDATES);
        if let Some(d) = warm_deps {
            hits.extend(d.find_static_methods(symbol, MAX_STATIC_CANDIDATES));
        }
        hits.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.owner_fqcn.cmp(&b.owner_fqcn))
        });
        for hit in hits {
            if seen.insert(hit.owner_fqcn.clone()) {
                out.push(QuickFixCandidate::StaticMethod {
                    owner_fqcn: hit.owner_fqcn,
                    method_name: hit.method_name,
                    params_signature: hit.params_signature,
                    return_type: hit.return_type,
                    priority: hit.priority,
                });
            }
        }
    }
    if is_type_like {
        let suffix = format!(".{symbol}");
        let mut push_type = |fqcn: &str| {
            out.push(QuickFixCandidate::Type {
                fqcn: fqcn.to_owned(),
                simple_name: symbol.to_owned(),
                priority: static_method_owner_priority(fqcn, false),
            });
        };
        if jdk.type_names_ready() {
            jdk.type_names()
                .filter(|name| name.ends_with(&suffix))
                .take(MAX_TYPE_CANDIDATES)
                .for_each(&mut push_type);
        }
        if let Some(d) = warm_deps {
            d.type_names()
                .iter()
                .filter(|name| name.ends_with(&suffix))
                .take(MAX_TYPE_CANDIDATES)
                .for_each(|name| push_type(name));
        }
    }
    out
}

/// Converts Level-2 LSP code actions into [`QuickFixItem`]s, skipping disabled actions and
/// imports `level1` already offers (`Import 'Objects' (java.util)` vs `Import class
/// 'java.util.Objects'`). Actions whose edit only touches `source` carry inline edits; all others
/// are lazy and executed through [`QuickFixExecuteSink`] by `lsp_action_index`.
#[must_use]
pub fn lsp_choices_to_items(
    choices: &[CodeActionChoice],
    source: &Path,
    level1: &[QuickFixItem],
) -> Vec<QuickFixItem> {
    let level1_fqcns: Vec<&str> = level1.iter().filter_map(|i| i.fqcn.as_deref()).collect();
    let level1_titles: HashSet<String> = level1
        .iter()
        .map(|i| i.title.trim().to_ascii_lowercase())
        .collect();
    let mut seen_titles: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for (index, choice) in choices.iter().enumerate() {
        if choice.disabled_reason.is_some() {
            continue;
        }
        let norm = choice.title.trim().to_ascii_lowercase();
        if level1_titles.contains(&norm) || !seen_titles.insert(norm) {
            continue;
        }
        if lsp_import_duplicates_level1(&choice.title, &level1_fqcns) {
            continue;
        }
        let inline = choice
            .edit
            .as_ref()
            .filter(|_| choice.command.is_none() && !choice.is_command_only)
            .and_then(|edit| inline_edits_for(edit, source));
        let is_quickfix = choice
            .kind
            .as_deref()
            .is_none_or(|kind| kind.starts_with("quickfix"));
        out.push(QuickFixItem {
            id: format!("lsp:{index}:{}", choice.title),
            kind: QuickFixKind::LspCodeAction,
            title: choice.title.clone(),
            detail: choice.kind.clone(),
            fqcn: None,
            edits: inline.unwrap_or_default(),
            preview: None,
            is_secondary: !is_quickfix,
            shows_lightbulb: is_quickfix,
            lsp_action_index: Some(index),
        });
    }
    out
}

/// `true` when an LSP import title (`Import 'Objects' (java.util)`) names an FQCN in `fqcns`.
fn lsp_import_duplicates_level1(title: &str, fqcns: &[&str]) -> bool {
    let lower = title.to_ascii_lowercase();
    if !lower.contains("import") {
        return false;
    }
    fqcns.iter().any(|fqcn| {
        if title.contains(fqcn) {
            return true;
        }
        let (package, simple) = fqcn.rsplit_once('.').unwrap_or(("", fqcn));
        title.contains(&format!("'{simple}'")) && title.contains(&format!("({package})"))
    })
}

/// Inline edits when `edit` only modifies `source` (no resource operations), else `None`.
fn inline_edits_for(
    edit: &NormalizedWorkspaceEdit,
    source: &Path,
) -> Option<Vec<CompletionTextEdit>> {
    if !edit.file_ops.is_empty() {
        return None;
    }
    if edit
        .text_edits
        .iter()
        .any(|file| file.file_path != source && !file.edits.is_empty())
    {
        return None;
    }
    let file = edit.edits_for(source)?;
    let edits: Vec<CompletionTextEdit> = file
        .edits
        .iter()
        .map(|e| CompletionTextEdit {
            start_utf16_line: e.range.start.row,
            start_utf16_col: e.range.start.column,
            end_utf16_line: e.range.end.row,
            end_utf16_col: e.range.end.column,
            new_text: e.new_text.clone(),
        })
        .collect();
    (!edits.is_empty()).then_some(edits)
}

async fn execute_lsp_action(
    request: &QuickFixExecuteRequest,
    backend: &QuickFixBackend,
) -> QuickFixExecuteOutcome {
    let failure = |message: &str| QuickFixExecuteOutcome {
        source_path: request.source_path.clone(),
        edits: Vec::new(),
        message: Some(message.to_owned()),
    };
    let Some((choice, cached_client)) =
        backend.cached_choice(request.request_id, request.lsp_action_index)
    else {
        return failure("Quick fix is no longer available");
    };
    let Some(client) = cached_client.or_else(|| backend.current_lsp()) else {
        return failure("Language server is not running");
    };
    let title = choice.title.clone();
    let abs_source = absolute_source(request.project_root.as_deref(), &request.source_path);
    match tokio::time::timeout(LSP_APPLY_TIMEOUT, apply_code_action(&client, choice)).await {
        Ok(Ok(outcome)) => {
            let edits = outcome
                .edit
                .edits_for(&abs_source)
                .map(|file| {
                    file.edits
                        .iter()
                        .map(|e| CompletionTextEdit {
                            start_utf16_line: e.range.start.row,
                            start_utf16_col: e.range.start.column,
                            end_utf16_line: e.range.end.row,
                            end_utf16_col: e.range.end.column,
                            new_text: e.new_text.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let touches_other_files = outcome
                .edit
                .text_edits
                .iter()
                .any(|f| f.file_path != abs_source && !f.edits.is_empty())
                || !outcome.edit.file_ops.is_empty();
            QuickFixExecuteOutcome {
                source_path: request.source_path.clone(),
                edits,
                message: touches_other_files
                    .then(|| format!("'{title}' changes other files; only this file was updated")),
            }
        }
        Ok(Err(err)) => failure(&format!("Quick fix '{title}' failed: {err}")),
        Err(_) => failure(&format!("Quick fix '{title}' timed out")),
    }
}

fn absolute_source(project_root: Option<&Path>, source_path: &Path) -> PathBuf {
    match project_root {
        Some(root) if source_path.is_relative() => root.join(source_path),
        _ => source_path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kova_buffer::Utf16Point;
    use kova_lsp_dap::lsp::{TextFileEdit, Utf16TextEdit};

    fn choice(title: &str, kind: &str, edit: Option<NormalizedWorkspaceEdit>) -> CodeActionChoice {
        CodeActionChoice {
            title: title.to_owned(),
            kind: Some(kind.to_owned()),
            is_preferred: false,
            disabled_reason: None,
            edit,
            command: None,
            is_command_only: false,
            raw_action: serde_json::Value::Null,
        }
    }

    fn import_edit(path: &Path, text: &str) -> NormalizedWorkspaceEdit {
        NormalizedWorkspaceEdit {
            file_ops: Vec::new(),
            text_edits: vec![TextFileEdit {
                file_path: path.to_path_buf(),
                expected_version: None,
                edits: vec![Utf16TextEdit {
                    range: Utf16Range::new(Utf16Point::new(2, 0), Utf16Point::new(2, 0)),
                    new_text: text.to_owned(),
                }],
            }],
        }
    }

    const SRC: &str = "package demo;\n\nclass App {\n    boolean f(Object o) { return nonNull(o); }\n    Objects x;\n}\n";

    fn level1_items(cursor_needle: &str, candidates: &[QuickFixCandidate]) -> Vec<QuickFixItem> {
        let snap = Buffer::from_text(SRC).snapshot();
        let cursor = SRC.find(cursor_needle).unwrap_or(0) + 1;
        QuickFixResolver::resolve(
            &snap,
            Path::new("src/demo/App.java"),
            cursor,
            candidates,
            &[],
            &[],
        )
    }

    #[test]
    fn merges_level2_lsp_actions_without_duplicate_imports() {
        let level1 = level1_items(
            "Objects x",
            &[QuickFixCandidate::Type {
                fqcn: "java.util.Objects".to_owned(),
                simple_name: "Objects".to_owned(),
                priority: 3,
            }],
        );
        assert!(
            level1.iter().any(|i| i.kind == QuickFixKind::ImportClass
                && i.fqcn.as_deref() == Some("java.util.Objects")),
            "{level1:#?}"
        );
        let source = Path::new("/ws/src/demo/App.java");
        let choices = vec![
            choice(
                "Import 'Objects' (java.util)",
                "quickfix",
                Some(import_edit(source, "import java.util.Objects;\n")),
            ),
            choice(
                "Import 'Objects' (com.google.common.base)",
                "quickfix",
                Some(import_edit(
                    source,
                    "import com.google.common.base.Objects;\n",
                )),
            ),
            choice("Create class 'Objects'", "quickfix", None),
            choice("Extract to local variable", "refactor.extract", None),
            choice("Extract to local variable", "refactor.extract", None),
        ];
        let items = lsp_choices_to_items(&choices, source, &level1);
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Import 'Objects' (com.google.common.base)",
                "Create class 'Objects'",
                "Extract to local variable",
            ]
        );
        assert_eq!(items[0].edits.len(), 1, "inline edit for current file");
        assert_eq!(items[0].lsp_action_index, Some(1));
        assert_eq!(items[1].edits, Vec::new(), "lazy action executes via sink");
        assert_eq!(items[1].lsp_action_index, Some(2));
        assert!(items[2].is_secondary && !items[0].is_secondary);
    }

    #[test]
    fn lsp_edits_touching_other_files_are_lazy() {
        let source = Path::new("/ws/src/demo/App.java");
        let other = Path::new("/ws/src/demo/Other.java");
        let mut edit = import_edit(source, "import x.Y;\n");
        edit.text_edits
            .extend(import_edit(other, "class Other {}\n").text_edits);
        let items = lsp_choices_to_items(&[choice("Move", "quickfix", Some(edit))], source, &[]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].edits, Vec::new());
    }

    #[test]
    fn disabled_lsp_actions_are_dropped() {
        let mut disabled = choice("Inline", "refactor.inline", None);
        disabled.disabled_reason = Some("not applicable".to_owned());
        assert_eq!(
            lsp_choices_to_items(&[disabled], Path::new("/a.java"), &[]),
            Vec::new()
        );
    }

    #[test]
    fn level1_static_method_candidates_produce_import_static_and_qualify() {
        let jdk = JdkOnDemandIndex::empty();
        let collected = collect_candidates("nonNull", true, false, &jdk, None, None);
        let candidates = if collected.is_empty() {
            vec![QuickFixCandidate::StaticMethod {
                owner_fqcn: "java.util.Objects".to_owned(),
                method_name: "nonNull".to_owned(),
                params_signature: Some("(Object)".to_owned()),
                return_type: Some("boolean".to_owned()),
                priority: 0,
            }]
        } else {
            collected
        };
        let items = level1_items("nonNull(o)", &candidates);
        let kinds: Vec<QuickFixKind> = items.iter().map(|i| i.kind).collect();
        assert!(
            kinds.contains(&QuickFixKind::ImportStaticMethod),
            "{items:#?}"
        );
        assert!(
            kinds.contains(&QuickFixKind::QualifyStaticCall),
            "{items:#?}"
        );
    }

    #[test]
    fn choice_cache_evicts_oldest_requests() {
        let mut cache = LspChoiceCache::default();
        for id in 0..=(MAX_CACHED_REQUESTS as u64) {
            cache.insert(id, vec![choice("A", "quickfix", None)], None);
        }
        assert!(cache.get(0, 0).is_none());
        assert!(cache.get(MAX_CACHED_REQUESTS as u64, 0).is_some());
        assert!(cache.get(MAX_CACHED_REQUESTS as u64, 1).is_none());
    }

    #[test]
    fn js_fix_result_builds_full_document_inline_quick_fix_item() {
        let source = "var a = 1\nconsole.log(a)\n";
        let snap = Buffer::from_text(source).snapshot();
        let fix = JsFixResult {
            tool: kova_toolchain::NodeJsToolKind::Eslint,
            fixed_text: "const a = 1;\nconsole.log(a);\n".to_owned(),
        };
        let item = js_fix_result_to_quick_fix_item(&snap, &fix);
        assert_eq!(item.id, "js_fix:eslint");
        assert_eq!(item.title, "Fix auto-fixable problems with ESLint");
        assert_eq!(item.detail.as_deref(), Some("quickfix.eslint"));
        assert!(item.shows_lightbulb);
        assert!(!item.is_secondary);
        assert_eq!(item.lsp_action_index, None);
        assert_eq!(item.edits.len(), 1);
        assert_eq!(item.edits[0].start_utf16_line, 0);
        assert_eq!(item.edits[0].start_utf16_col, 0);
        assert_eq!(item.edits[0].end_utf16_line, 2);
        assert_eq!(item.edits[0].end_utf16_col, 0);
        assert_eq!(item.edits[0].new_text, fix.fixed_text);
    }
}
