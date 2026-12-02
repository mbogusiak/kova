//! Host side of Hover Quick Documentation (`KOVA-075`):
//!
//! - **Level 1 (`< 15 ms`):** instant local/workspace resolution via
//!   `kova_core::hover::resolve_local_hover_doc` (current file, open buffers, workspace files,
//!   module detection).
//! - **Level 1.5 (Zero-`jdt.ls` external lookup):** resolves external JDK `.jmod` / `rt.jar`,
//!   dependency `.jar`, and [`JvmIndexSnapshot`] types & members immediately using
//!   [`ExternalClassLocator`], [`JdkOnDemandIndex`], and [`kova_jvm_index::signature`], with
//!   optional Javadoc extraction from JDK `lib/src.zip` when present.
//! - **Level 2 (`jdt.ls`):** asynchronous `textDocument/hover` (`800 ms` timeout) for Java files,
//!   merged cleanly into an already open card or displayed when Level 1/1.5 had no match.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use kova_buffer::Buffer;
use kova_config::KovaPaths;
use kova_core::hover::{
    HoverDocOrigin, HoverJavadoc, HoverJumpTarget, HoverQuickDoc, HoverSymbolKind,
    parse_doc_comment, parse_lsp_hover_markdown, resolve_local_hover_doc,
    resolve_workspace_module_name, tokenize_signature,
};
use kova_core::navigation::{
    ExternalTargetCandidates, SourceLanguageKind, SymbolQuery, extract_symbol_query,
    resolve_external_fqcn_candidates,
};
use kova_jvm_index::{
    BytecodeScanOptions, DecodedClassSignature, DependencyArchiveConfig, DependencyArchiveIndex,
    ExternalClassLocator, JdkOnDemandIndex, JvmIndexSnapshot, JvmMemberEntry, JvmModifiers,
    JvmSourceOrigin, JvmSymbolKind, JvmTypeEntry, JvmVisibility, LocatedClassBytes,
    decode_class_header_signature, parse_class_bytes, split_display_signature,
};
use kova_lsp_dap::lsp::features::hover;
use kova_lsp_dap::lsp::{JdtlsClient, LspLifecycleState, path_to_lsp_uri};
use kova_toolchain::{JdkDiscoveryRoots, discover_jdks};
use kova_ui::{HoverDocOutcome, HoverDocRequest, HoverDocSink};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::AppEvent;
use crate::definition::{find_member_or_type_declaration, utf16_point_at_byte};

/// Timeout applied to asynchronous Level-2 `textDocument/hover` queries (`KOVA-075`).
const LSP_HOVER_TIMEOUT: Duration = Duration::from_millis(800);
/// Maximum inheritance depth when searching for inherited external members.
const MAX_MEMBER_LOOKUP_DEPTH: usize = 8;

/// Host backend maintaining the on-demand JDK index, optional workspace [`JvmIndexSnapshot`],
/// dependency `.jar` indexes, and optional active [`JdtlsClient`].
#[derive(Clone, Default)]
pub struct HoverDocBackend {
    jdk_index: Arc<OnceLock<Arc<JdkOnDemandIndex>>>,
    workspace_snapshot: Arc<Mutex<Option<Arc<JvmIndexSnapshot>>>>,
    lsp_client: Arc<Mutex<Option<Arc<JdtlsClient>>>>,
    dependencies: DependencySource,
}

#[derive(Clone, Default)]
enum DependencySource {
    #[default]
    HostEnv,
    Disabled,
    Explicit(Arc<DependencyArchiveIndex>),
}

static HOST_HOVER_DEP_INDEXES: OnceLock<
    Mutex<HashMap<Option<PathBuf>, Arc<DependencyArchiveIndex>>>,
> = OnceLock::new();

impl std::fmt::Debug for HoverDocBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HoverDocBackend").finish_non_exhaustive()
    }
}

impl HoverDocBackend {
    /// Creates a lazy Quick Documentation backend that discovers local JDKs on first use.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a backend pre-configured with an explicit [`JdkOnDemandIndex`] (for isolated
    /// tests or custom JDK paths).
    #[must_use]
    pub fn with_jdk_index(jdk: Arc<JdkOnDemandIndex>) -> Self {
        let lock = OnceLock::new();
        drop(lock.set(jdk));
        Self {
            jdk_index: Arc::new(lock),
            workspace_snapshot: Arc::new(Mutex::new(None)),
            lsp_client: Arc::new(Mutex::new(None)),
            dependencies: DependencySource::Disabled,
        }
    }

    /// Uses `index` for dependency `.jar` bytecode lookups (`KOVA-075`).
    #[must_use]
    pub fn with_dependency_index(mut self, index: Arc<DependencyArchiveIndex>) -> Self {
        self.dependencies = DependencySource::Explicit(index);
        self
    }

    /// Attaches an active [`JdtlsClient`] for asynchronous Level-2 Java hover enrichment.
    pub fn attach_lsp_client(&self, client: Arc<JdtlsClient>) {
        *self
            .lsp_client
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(client);
    }

    /// Attaches a workspace [`JvmIndexSnapshot`] consulted before `.jmod` / `.jar` disk lookups.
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

    pub(crate) fn current_snapshot(&self) -> Option<Arc<JvmIndexSnapshot>> {
        self.workspace_snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn get_or_init_jdk(&self) -> Arc<JdkOnDemandIndex> {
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

    pub(crate) fn dependency_index_for(
        &self,
        project_root: Option<&Path>,
    ) -> Option<Arc<DependencyArchiveIndex>> {
        match &self.dependencies {
            DependencySource::Disabled => None,
            DependencySource::Explicit(index) => Some(Arc::clone(index)),
            DependencySource::HostEnv => {
                let map = HOST_HOVER_DEP_INDEXES.get_or_init(|| Mutex::new(HashMap::new()));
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
                        .name("kova-hover-deps".to_owned())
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

/// Creates the default [`HoverDocSink`] installed on [`kova_ui::WorkspaceShell`].
#[must_use]
pub fn hover_doc_sink(runtime: Handle, events: mpsc::UnboundedSender<AppEvent>) -> HoverDocSink {
    hover_doc_sink_with_backend(runtime, events, HoverDocBackend::new())
}

/// Creates a [`HoverDocSink`] backed by an explicit [`HoverDocBackend`].
#[must_use]
pub fn hover_doc_sink_with_backend(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
    backend: HoverDocBackend,
) -> HoverDocSink {
    Arc::new(move |request: HoverDocRequest| {
        let events = events.clone();
        let backend = backend.clone();
        runtime.spawn(async move {
            resolve_and_emit(request, backend, events).await;
        });
    })
}

async fn resolve_and_emit(
    request: HoverDocRequest,
    backend: HoverDocBackend,
    events: mpsc::UnboundedSender<AppEvent>,
) {
    let request_id = request.request_id;
    let language = SourceLanguageKind::from_path(&request.source_path);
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
    let offline = tokio::task::spawn_blocking(move || {
        resolve_offline(&req_clone, &backend_clone, language, has_lsp)
    })
    .await;

    let Ok((outcome1, query_opt, snapshot)) = offline else {
        drop(events.send(AppEvent::HoverDocResolved {
            request_id,
            outcome: Box::new(HoverDocOutcome::Empty { is_final: !has_lsp }),
        }));
        return;
    };

    let should_emit_immediate = matches!(outcome1, HoverDocOutcome::Ready { .. }) || !has_lsp;
    if should_emit_immediate {
        drop(events.send(AppEvent::HoverDocResolved {
            request_id,
            outcome: Box::new(outcome1),
        }));
    }

    let Some(client) = lsp_client else {
        return;
    };
    let Some(query) = query_opt else {
        drop(events.send(AppEvent::HoverDocResolved {
            request_id,
            outcome: Box::new(HoverDocOutcome::Empty { is_final: true }),
        }));
        return;
    };

    let abs_source = match (&request.project_root, &request.source_path) {
        (Some(root), rel) if rel.is_relative() => root.join(rel),
        (_, path) => path.clone(),
    };
    let Ok(uri) = path_to_lsp_uri(&abs_source) else {
        drop(events.send(AppEvent::HoverDocResolved {
            request_id,
            outcome: Box::new(HoverDocOutcome::Empty { is_final: true }),
        }));
        return;
    };

    let pos = utf16_point_at_byte(&snapshot, request.cursor_byte);
    let lsp_outcome =
        match tokio::time::timeout(LSP_HOVER_TIMEOUT, hover(&client, uri.as_str(), pos)).await {
            Ok(Ok(Some(info))) => {
                let (sig_opt, javadoc_opt) = parse_lsp_hover_markdown(&info.contents);
                let signature = sig_opt.unwrap_or_default();
                let signature_tokens = tokenize_signature(&signature);
                let doc = HoverQuickDoc {
                    symbol_name: query.ident,
                    kind: HoverSymbolKind::Unknown,
                    package_or_container: None,
                    fqcn: None,
                    signature,
                    signature_tokens,
                    javadoc: javadoc_opt,
                    origin: None,
                    source_target: None,
                };
                if doc.signature.is_empty()
                    && doc.javadoc.as_ref().is_none_or(HoverJavadoc::is_empty)
                {
                    HoverDocOutcome::Empty { is_final: true }
                } else {
                    HoverDocOutcome::Ready {
                        doc,
                        ident_range: query.ident_range,
                        is_final: true,
                    }
                }
            }
            _ => HoverDocOutcome::Empty { is_final: true },
        };

    drop(events.send(AppEvent::HoverDocResolved {
        request_id,
        outcome: Box::new(lsp_outcome),
    }));
}

fn resolve_offline(
    request: &HoverDocRequest,
    backend: &HoverDocBackend,
    language: SourceLanguageKind,
    has_lsp: bool,
) -> (
    HoverDocOutcome,
    Option<SymbolQuery>,
    kova_buffer::BufferSnapshot,
) {
    let buffer = Buffer::from_text(&request.source_text);
    let snapshot = buffer.snapshot();
    let query_opt = extract_symbol_query(&snapshot, &request.source_path, request.cursor_byte);

    // Level 1: current file, open buffers, workspace files.
    if let Some(local) = resolve_local_hover_doc(
        &snapshot,
        &request.source_path,
        request.cursor_byte,
        &request.open_buffers,
        request.project_root.as_deref(),
        &request.workspace_files,
    ) {
        return (
            HoverDocOutcome::Ready {
                doc: local.doc,
                ident_range: local.ident_range,
                is_final: !has_lsp,
            },
            query_opt,
            snapshot,
        );
    }

    // Level 1.5: zero-jdt.ls lookup in `JvmIndexSnapshot` + `JdkOnDemandIndex` + `DependencyArchiveIndex`.
    if matches!(
        language,
        SourceLanguageKind::Java | SourceLanguageKind::Kotlin
    ) && let Some(query) = query_opt.as_ref()
    {
        let candidates = resolve_external_fqcn_candidates(query, &request.source_text);
        if !candidates.fqcns.is_empty() {
            let jdk = backend.get_or_init_jdk();
            let jvm_snapshot = backend.current_snapshot();
            let deps = backend.dependency_index_for(request.project_root.as_deref());
            if let Some(doc) = resolve_level15_hover_doc(
                query,
                &candidates,
                &request.source_text,
                &jdk,
                jvm_snapshot.as_deref(),
                deps,
                request.project_root.as_deref(),
            ) {
                return (
                    HoverDocOutcome::Ready {
                        doc,
                        ident_range: query.ident_range.clone(),
                        is_final: !has_lsp,
                    },
                    query_opt,
                    snapshot,
                );
            }
        }
    }

    (
        HoverDocOutcome::Empty { is_final: !has_lsp },
        query_opt,
        snapshot,
    )
}

fn resolve_level15_hover_doc(
    query: &SymbolQuery,
    candidates: &ExternalTargetCandidates,
    source_text: &str,
    jdk: &Arc<JdkOnDemandIndex>,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    deps: Option<Arc<DependencyArchiveIndex>>,
    project_root: Option<&Path>,
) -> Option<HoverQuickDoc> {
    let dep_index = deps.unwrap_or_else(|| Arc::new(DependencyArchiveIndex::empty()));
    let locator = ExternalClassLocator::new(Arc::clone(jdk), dep_index);

    let effective_fqcns = resolve_field_chain_fqcns(candidates, jvm_snapshot, &locator);

    if let Some(member_name) = candidates.member_name.as_deref() {
        let prefer_callable = source_text
            .get(query.ident_range.end..)
            .is_some_and(|rest| rest.trim_start().starts_with('('));
        for owner_fqcn in &effective_fqcns {
            if let Some(doc) = resolve_external_member_doc(
                owner_fqcn,
                member_name,
                prefer_callable,
                jdk,
                jvm_snapshot,
                &locator,
                project_root,
            ) {
                return Some(doc);
            }
        }
        return None;
    }

    // Type-level lookup (e.g. `List`, `ArrayList`, `Service`).
    for cand_fqcn in &effective_fqcns {
        if let Some(doc) =
            resolve_external_type_doc(cand_fqcn, jdk, jvm_snapshot, &locator, project_root)
        {
            return Some(doc);
        }
    }
    None
}

fn resolve_field_chain_fqcns(
    candidates: &ExternalTargetCandidates,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    locator: &ExternalClassLocator,
) -> Vec<String> {
    if candidates.field_chain.is_empty() {
        return candidates.fqcns.clone();
    }
    let mut resolved = Vec::new();
    for start_fqcn in &candidates.fqcns {
        let mut cur_fqcn = start_fqcn.clone();
        let mut chain_ok = true;
        for field_name in &candidates.field_chain {
            if let Some(next_fqcn) =
                locator
                    .jdk_index()
                    .resolve_field_type(&cur_fqcn, field_name, jvm_snapshot)
            {
                cur_fqcn = next_fqcn;
                continue;
            }
            let Some(located) = locator.locate_candidates(std::slice::from_ref(&cur_fqcn)) else {
                chain_ok = false;
                break;
            };
            let Some(next_fqcn) = resolve_field_type_from_bytes(&located, field_name) else {
                chain_ok = false;
                break;
            };
            cur_fqcn = next_fqcn;
        }
        if chain_ok {
            resolved.push(cur_fqcn);
        }
    }
    if resolved.is_empty() {
        candidates.fqcns.clone()
    } else {
        resolved
    }
}

fn resolve_field_type_from_bytes(located: &LocatedClassBytes, field_name: &str) -> Option<String> {
    let opts = BytecodeScanOptions {
        include_members: true,
        include_private_members: true,
        include_package_private_classes: true,
        skip_anonymous_and_synthetic: false,
        ..BytecodeScanOptions::default()
    };
    let origin = origin_from_located(located);
    let unit = parse_class_bytes(&located.bytes, origin, &opts).ok()??;
    let field = unit
        .members
        .into_iter()
        .find(|m| m.kind == JvmSymbolKind::Field && m.name == field_name)?;
    let trimmed = field.descriptor.trim();
    trimmed
        .strip_prefix('L')
        .and_then(|s| s.strip_suffix(';'))
        .map(|internal| internal.replace('/', "."))
}

fn resolve_external_type_doc(
    fqcn: &str,
    jdk: &JdkOnDemandIndex,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    locator: &ExternalClassLocator,
    project_root: Option<&Path>,
) -> Option<HoverQuickDoc> {
    let snapshot_ty = jvm_snapshot
        .and_then(|s| s.resolve_fqcn(fqcn).or_else(|| s.resolve_binary_name(fqcn)))
        .cloned();
    let located = locator.locate_candidates(&[fqcn.to_owned()]);

    let (ty, decoded_sig) = if let Some(loc) = located.as_ref() {
        let opts = BytecodeScanOptions {
            include_members: false,
            include_private_members: false,
            include_package_private_classes: true,
            skip_anonymous_and_synthetic: true,
            ..BytecodeScanOptions::default()
        };
        let parsed = parse_class_bytes(&loc.bytes, origin_from_located(loc), &opts)
            .ok()
            .flatten()
            .map(|u| u.ty);
        let decoded = decode_class_header_signature(&loc.bytes);
        let ty = snapshot_ty.or(parsed)?;
        (ty, decoded)
    } else if let Some(ty) = snapshot_ty {
        (ty, None)
    } else {
        let unit = jdk.lookup_class(fqcn)?;
        (unit.ty, None)
    };

    let signature = format_jvm_type_signature(&ty, decoded_sig.as_ref());
    let signature_tokens = tokenize_signature(&signature);
    let javadoc = extract_jdk_source_javadoc(jdk, &ty.fqcn, None, &ty.simple_name);
    let origin = origin_from_jvm_source_origin(&ty.origin, project_root);
    let source_target = Some(jump_target_from_origin(&ty.origin, &ty.fqcn, None));

    Some(HoverQuickDoc {
        symbol_name: ty.simple_name.clone(),
        kind: map_jvm_symbol_kind(ty.kind),
        package_or_container: (!ty.package_name.is_empty()).then_some(ty.package_name),
        fqcn: Some(ty.fqcn),
        signature,
        signature_tokens,
        javadoc,
        origin,
        source_target,
    })
}

fn resolve_external_member_doc(
    owner_fqcn: &str,
    member_name: &str,
    prefer_callable: bool,
    jdk: &JdkOnDemandIndex,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    locator: &ExternalClassLocator,
    project_root: Option<&Path>,
) -> Option<HoverQuickDoc> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back((owner_fqcn.to_owned(), 0usize));

    while let Some((cur_fqcn, depth)) = queue.pop_front() {
        if !visited.insert(cur_fqcn.clone()) {
            continue;
        }
        let Some((ty, members)) = load_type_and_members(&cur_fqcn, jdk, jvm_snapshot, locator)
        else {
            continue;
        };

        if let Some(member) = pick_matching_member(&members, member_name, prefer_callable) {
            let source_params = jdk.source_parameter_lists(&ty.fqcn);
            let signature = format_jvm_member_signature(member, &ty, &source_params);
            let signature_tokens = tokenize_signature(&signature);
            let javadoc =
                extract_jdk_source_javadoc(jdk, &ty.fqcn, Some(member_name), &ty.simple_name);
            let origin = origin_from_jvm_source_origin(&ty.origin, project_root);
            let source_target = Some(jump_target_from_origin(
                &ty.origin,
                &ty.fqcn,
                Some(member_name),
            ));
            let kind = map_jvm_symbol_kind(member.kind);

            return Some(HoverQuickDoc {
                symbol_name: member.name.clone(),
                kind,
                package_or_container: Some(ty.fqcn.clone()),
                fqcn: Some(format!("{}.{}", ty.fqcn, member.name)),
                signature,
                signature_tokens,
                javadoc,
                origin,
                source_target,
            });
        }

        if depth < MAX_MEMBER_LOOKUP_DEPTH {
            if let Some(sup) = ty.super_fqcn {
                queue.push_back((sup, depth + 1));
            }
            for iface in ty.interfaces {
                queue.push_back((iface, depth + 1));
            }
        }
    }

    None
}

fn load_type_and_members(
    fqcn: &str,
    jdk: &JdkOnDemandIndex,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    locator: &ExternalClassLocator,
) -> Option<(JvmTypeEntry, Vec<JvmMemberEntry>)> {
    if let Some(snap) = jvm_snapshot
        && let Some(ty) = snap
            .resolve_fqcn(fqcn)
            .or_else(|| snap.resolve_binary_name(fqcn))
    {
        let members = snap.members_of(&ty.fqcn).to_vec();
        return Some((ty.clone(), members));
    }

    if let Some(located) = locator.locate_candidates(&[fqcn.to_owned()]) {
        let opts = BytecodeScanOptions {
            include_members: true,
            include_private_members: false,
            include_package_private_classes: true,
            skip_anonymous_and_synthetic: true,
            ..BytecodeScanOptions::default()
        };
        if let Ok(Some(unit)) =
            parse_class_bytes(&located.bytes, origin_from_located(&located), &opts)
        {
            return Some((unit.ty, unit.members));
        }
    }

    jdk.lookup_class(fqcn).map(|unit| (unit.ty, unit.members))
}

fn pick_matching_member<'a>(
    members: &'a [JvmMemberEntry],
    member_name: &str,
    prefer_callable: bool,
) -> Option<&'a JvmMemberEntry> {
    let mut matches: Vec<&JvmMemberEntry> = members
        .iter()
        .filter(|m| m.name == member_name && !m.modifiers.is_synthetic)
        .collect();
    if matches.is_empty() {
        return None;
    }
    matches.sort_by_key(|m| {
        let kind_rank = match (prefer_callable, m.kind) {
            (true, JvmSymbolKind::Method | JvmSymbolKind::Constructor)
            | (false, JvmSymbolKind::Field) => 0u8,
            _ => 1u8,
        };
        let vis_rank = match m.modifiers.visibility {
            JvmVisibility::Public => 0u8,
            JvmVisibility::Protected => 1u8,
            JvmVisibility::PackagePrivate | JvmVisibility::Internal => 2u8,
            JvmVisibility::Private => 3u8,
        };
        (kind_rank, vis_rank, m.display_signature.len())
    });
    matches.into_iter().next()
}

fn format_jvm_type_signature(
    ty: &JvmTypeEntry,
    decoded_sig: Option<&DecodedClassSignature>,
) -> String {
    let mut out = String::new();
    push_visibility_prefix(&mut out, ty.modifiers.visibility);
    if ty.modifiers.is_sealed {
        out.push_str("sealed ");
    }
    if ty.modifiers.is_abstract && ty.kind == JvmSymbolKind::Class {
        out.push_str("abstract ");
    }
    if ty.modifiers.is_static && ty.binary_name.contains('$') {
        out.push_str("static ");
    }
    if ty.modifiers.is_final && ty.kind == JvmSymbolKind::Class {
        out.push_str("final ");
    }

    let kw = match ty.kind {
        JvmSymbolKind::Interface => "interface",
        JvmSymbolKind::Enum => "enum",
        JvmSymbolKind::Record => "record",
        JvmSymbolKind::Annotation => "@interface",
        JvmSymbolKind::Object => "object",
        _ => "class",
    };
    out.push_str(kw);
    out.push(' ');
    out.push_str(&ty.simple_name);

    if let Some(sig) = decoded_sig {
        if let Some(tp) = &sig.type_parameters {
            out.push_str(tp);
        }
        if ty.kind == JvmSymbolKind::Interface {
            if !sig.interfaces.is_empty() {
                out.push_str(" extends ");
                out.push_str(&sig.interfaces.join(", "));
            }
        } else {
            let skip_super = matches!(
                sig.superclass.as_str(),
                "Object"
                    | "java.lang.Object"
                    | "Enum"
                    | "java.lang.Enum"
                    | "Record"
                    | "java.lang.Record"
            ) || sig.superclass.starts_with("Enum<")
                || sig.superclass.starts_with("java.lang.Enum<");
            if !skip_super {
                out.push_str(" extends ");
                out.push_str(&sig.superclass);
            }
            if !sig.interfaces.is_empty() {
                out.push_str(" implements ");
                out.push_str(&sig.interfaces.join(", "));
            }
        }
    } else if ty.kind == JvmSymbolKind::Interface {
        if !ty.interfaces.is_empty() {
            let short_ifaces: Vec<&str> = ty.interfaces.iter().map(|s| short_name(s)).collect();
            out.push_str(" extends ");
            out.push_str(&short_ifaces.join(", "));
        }
    } else {
        if let Some(sup) = ty.super_fqcn.as_deref()
            && !matches!(
                sup,
                "java.lang.Object" | "java.lang.Enum" | "java.lang.Record"
            )
        {
            out.push_str(" extends ");
            out.push_str(short_name(sup));
        }
        if !ty.interfaces.is_empty() {
            let short_ifaces: Vec<&str> = ty.interfaces.iter().map(|s| short_name(s)).collect();
            out.push_str(" implements ");
            out.push_str(&short_ifaces.join(", "));
        }
    }

    out
}

fn format_jvm_member_signature(
    member: &JvmMemberEntry,
    owner: &JvmTypeEntry,
    source_params: &kova_jvm_index::SourceParamTableView,
) -> String {
    let mut out = String::new();
    push_visibility_prefix(&mut out, member.modifiers.visibility);
    if member.modifiers.is_static {
        out.push_str("static ");
    }
    if member.modifiers.is_final {
        out.push_str("final ");
    }
    if member.modifiers.is_abstract && owner.kind != JvmSymbolKind::Interface {
        out.push_str("abstract ");
    }

    let (params_opt, ret_opt) = split_display_signature(member.kind, &member.display_signature);
    match member.kind {
        JvmSymbolKind::Field => {
            let ty = ret_opt.unwrap_or_else(|| "Object".to_owned());
            out.push_str(&ty);
            out.push(' ');
            out.push_str(&member.name);
        }
        JvmSymbolKind::Constructor => {
            let params = params_opt.unwrap_or_else(|| "()".to_owned());
            let named = source_params
                .match_params(&owner.simple_name, &params)
                .unwrap_or(params);
            out.push_str(&owner.simple_name);
            out.push_str(&named);
        }
        _ => {
            let ret = ret_opt.unwrap_or_else(|| "void".to_owned());
            let params = params_opt.unwrap_or_else(|| "()".to_owned());
            let named = source_params
                .match_params(&member.name, &params)
                .unwrap_or(params);
            out.push_str(&ret);
            out.push(' ');
            out.push_str(&member.name);
            out.push_str(&named);
        }
    }

    out
}

fn push_visibility_prefix(out: &mut String, vis: JvmVisibility) {
    match vis {
        JvmVisibility::Public => out.push_str("public "),
        JvmVisibility::Protected => out.push_str("protected "),
        JvmVisibility::Private => out.push_str("private "),
        JvmVisibility::PackagePrivate | JvmVisibility::Internal => {}
    }
}

fn short_name(fqcn: &str) -> &str {
    fqcn.rsplit('.').next().unwrap_or(fqcn)
}

fn extract_jdk_source_javadoc(
    jdk: &JdkOnDemandIndex,
    fqcn: &str,
    member_name: Option<&str>,
    simple_name: &str,
) -> Option<HoverJavadoc> {
    let src = jdk.read_source_text(fqcn)?;
    let (line_1based, _) = find_member_or_type_declaration(&src, member_name, simple_name);
    let decl_idx = line_1based.checked_sub(1)?;
    let lines: Vec<&str> = src.lines().collect();
    parse_doc_comment(&lines, decl_idx)
}

fn origin_from_located(located: &LocatedClassBytes) -> JvmSourceOrigin {
    if located
        .archive_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("jmod"))
    {
        JvmSourceOrigin::JmodEntry {
            jmod_path: located.archive_path.clone(),
            entry_name: located.entry_name.clone(),
        }
    } else {
        JvmSourceOrigin::JarEntry {
            jar_path: located.archive_path.clone(),
            entry_name: located.entry_name.clone(),
        }
    }
}

fn origin_from_jvm_source_origin(
    origin: &JvmSourceOrigin,
    project_root: Option<&Path>,
) -> Option<HoverDocOrigin> {
    match origin {
        JvmSourceOrigin::ProjectSource { rel_path, .. } => {
            resolve_workspace_module_name(project_root, rel_path).map(|name| {
                HoverDocOrigin::WorkspaceModule {
                    name,
                    rel_path: rel_path.clone(),
                }
            })
        }
        JvmSourceOrigin::JarEntry { jar_path, .. } => jar_path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(|jar_name| HoverDocOrigin::JarArchive {
                jar_name: jar_name.to_owned(),
            }),
        JvmSourceOrigin::JmodEntry { jmod_path, .. } => jmod_path
            .file_stem()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(|module_name| HoverDocOrigin::JdkModule {
                module_name: module_name.to_owned(),
            }),
        JvmSourceOrigin::ClassFile { path } => path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(|label| HoverDocOrigin::BytecodeClass {
                label: label.to_owned(),
            }),
    }
}

fn jump_target_from_origin(
    origin: &JvmSourceOrigin,
    fqcn: &str,
    member_name: Option<&str>,
) -> HoverJumpTarget {
    match origin {
        JvmSourceOrigin::ProjectSource {
            rel_path,
            line,
            column,
        } => HoverJumpTarget::WorkspaceFile {
            rel_path: rel_path.clone(),
            line: usize::try_from(*line).unwrap_or(0) + 1,
            column: usize::try_from(*column).unwrap_or(0) + 1,
        },
        JvmSourceOrigin::JarEntry { .. }
        | JvmSourceOrigin::JmodEntry { .. }
        | JvmSourceOrigin::ClassFile { .. } => HoverJumpTarget::ExternalFqcn {
            fqcn: fqcn.to_owned(),
            member_name: member_name.map(str::to_owned),
        },
    }
}

const fn map_jvm_symbol_kind(kind: JvmSymbolKind) -> HoverSymbolKind {
    match kind {
        JvmSymbolKind::Class => HoverSymbolKind::Class,
        JvmSymbolKind::Interface => HoverSymbolKind::Interface,
        JvmSymbolKind::Enum => HoverSymbolKind::Enum,
        JvmSymbolKind::Record => HoverSymbolKind::Record,
        JvmSymbolKind::Annotation => HoverSymbolKind::Annotation,
        JvmSymbolKind::Object => HoverSymbolKind::Object,
        JvmSymbolKind::Method => HoverSymbolKind::Method,
        JvmSymbolKind::Constructor => HoverSymbolKind::Constructor,
        JvmSymbolKind::Field => HoverSymbolKind::Field,
    }
}

/// Ensures `JvmModifiers` remains reachable for future modifier extensions without unused lints.
#[allow(dead_code, reason = "helper kept aligned with JvmModifiers surface")]
const fn _has_public_visibility(mods: JvmModifiers) -> bool {
    matches!(mods.visibility, JvmVisibility::Public)
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        clippy::too_many_lines,
        reason = "integration tests set up mock archives/LSP streams and assert on payloads"
    )]

    use std::io::Write as _;

    use kova_core::hover::HoverDocTrigger;
    use kova_jvm_index::ParsedClassUnit;
    use kova_lsp_dap::lsp::{ClientRuntimeConfig, LspEvent};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::build_io_runtime;

    fn cp_add_utf8(cp: &mut Vec<Vec<u8>>, s: &str) -> u16 {
        let mut e = vec![1];
        e.extend_from_slice(&u16::try_from(s.len()).unwrap().to_be_bytes());
        e.extend_from_slice(s.as_bytes());
        cp.push(e);
        u16::try_from(cp.len()).unwrap()
    }

    fn cp_add_class(cp: &mut Vec<Vec<u8>>, internal: &str) -> u16 {
        let name_idx = cp_add_utf8(cp, internal);
        let mut e = vec![7];
        e.extend_from_slice(&name_idx.to_be_bytes());
        cp.push(e);
        u16::try_from(cp.len()).unwrap()
    }

    pub(crate) fn build_class_bytes(
        internal_name: &str,
        super_internal: &str,
        access_flags: u16,
        class_signature: Option<&str>,
        methods: &[(&str, &str, u16)],
        fields: &[(&str, &str, u16)],
    ) -> Vec<u8> {
        let mut cp: Vec<Vec<u8>> = Vec::new();
        let this_idx = cp_add_class(&mut cp, internal_name);
        let super_idx = cp_add_class(&mut cp, super_internal);
        let sig_attr_name_idx = class_signature.map(|_| cp_add_utf8(&mut cp, "Signature"));
        let sig_val_idx = class_signature.map(|s| cp_add_utf8(&mut cp, s));

        let mut field_entries = Vec::new();
        for &(name, desc, flags) in fields {
            field_entries.push((
                cp_add_utf8(&mut cp, name),
                cp_add_utf8(&mut cp, desc),
                flags,
            ));
        }

        let mut method_entries = Vec::new();
        for &(name, desc, flags) in methods {
            method_entries.push((
                cp_add_utf8(&mut cp, name),
                cp_add_utf8(&mut cp, desc),
                flags,
            ));
        }

        let mut out = Vec::new();
        out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&61u16.to_be_bytes());
        out.extend_from_slice(&u16::try_from(cp.len() + 1).unwrap().to_be_bytes());
        for entry in &cp {
            out.extend_from_slice(entry);
        }
        out.extend_from_slice(&access_flags.to_be_bytes());
        out.extend_from_slice(&this_idx.to_be_bytes());
        out.extend_from_slice(&super_idx.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // interfaces
        out.extend_from_slice(&u16::try_from(field_entries.len()).unwrap().to_be_bytes());
        for (n, d, flags) in field_entries {
            out.extend_from_slice(&flags.to_be_bytes());
            out.extend_from_slice(&n.to_be_bytes());
            out.extend_from_slice(&d.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
        }
        out.extend_from_slice(&u16::try_from(method_entries.len()).unwrap().to_be_bytes());
        for (n, d, flags) in method_entries {
            out.extend_from_slice(&flags.to_be_bytes());
            out.extend_from_slice(&n.to_be_bytes());
            out.extend_from_slice(&d.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
        }
        if let (Some(attr_name), Some(sig_val)) = (sig_attr_name_idx, sig_val_idx) {
            out.extend_from_slice(&1u16.to_be_bytes());
            out.extend_from_slice(&attr_name.to_be_bytes());
            out.extend_from_slice(&2u32.to_be_bytes());
            out.extend_from_slice(&sig_val.to_be_bytes());
        } else {
            out.extend_from_slice(&0u16.to_be_bytes());
        }
        out
    }

    pub(crate) fn write_jmod(path: &Path, entries: &[(&str, &[u8])]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut zip_buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut zip_buf);
            for (name, bytes) in entries {
                zip.start_file(*name, SimpleFileOptions::default()).unwrap();
                zip.write_all(bytes).unwrap();
            }
            zip.finish().unwrap();
        }
        let mut raw = Vec::from(*b"JM\x01\x00");
        raw.extend_from_slice(&zip_buf.into_inner());
        std::fs::write(path, raw).unwrap();
    }

    fn write_jar(path: &Path, entries: &[(&str, &[u8])]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        for (name, bytes) in entries {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn resolves_workspace_and_snapshot_and_jar_and_jmod_without_jdtls() {
        let runtime = build_io_runtime().expect("runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();

        // Mock JDK `java.base.jmod` with `java.util.List<E>` and `Objects.requireNonNull`.
        let list_bytes = build_class_bytes(
            "java/util/List",
            "java/lang/Object",
            0x0601, // ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT
            Some("<E:Ljava/lang/Object;>Ljava/lang/Object;Ljava/util/Collection<TE;>;"),
            &[("add", "(Ljava/lang/Object;)Z", 0x0401)],
            &[],
        );
        let jmod_path = root.join("jdk/jmods/java.base.jmod");
        write_jmod(&jmod_path, &[("classes/java/util/List.class", &list_bytes)]);
        let jdk_index = Arc::new(JdkOnDemandIndex::from_jdk_home(&root.join("jdk")));

        // Mock Gradle dependency `.jar` in `<project>/libs/spring-data-commons-3.2.0.jar`.
        let repo_bytes = build_class_bytes(
            "org/springframework/data/repository/CrudRepository",
            "java/lang/Object",
            0x0601,
            Some("<T:Ljava/lang/Object;ID:Ljava/lang/Object;>Ljava/lang/Object;"),
            &[(
                "findById",
                "(Ljava/lang/Object;)Ljava/util/Optional;",
                0x0401,
            )],
            &[],
        );
        let jar_path = root.join("libs/spring-data-commons-3.2.0.jar");
        write_jar(
            &jar_path,
            &[(
                "org/springframework/data/repository/CrudRepository.class",
                &repo_bytes,
            )],
        );
        let dep_index = Arc::new(DependencyArchiveIndex::new(DependencyArchiveConfig {
            project_root: Some(root.clone()),
            max_jar_count: 32,
            ..DependencyArchiveConfig::default()
        }));
        dep_index.warm();

        // Mock JvmIndexSnapshot with an indexed project/external type.
        let snap_type = JvmTypeEntry {
            fqcn: "com.acme.BillingClient".to_owned(),
            binary_name: "com.acme.BillingClient".to_owned(),
            simple_name: "BillingClient".to_owned(),
            package_name: "com.acme".to_owned(),
            kind: JvmSymbolKind::Class,
            modifiers: JvmModifiers {
                visibility: JvmVisibility::Public,
                is_final: true,
                ..JvmModifiers::default()
            },
            super_fqcn: None,
            interfaces: vec![],
            origin: JvmSourceOrigin::JarEntry {
                jar_path: root.join("libs/billing-1.0.0.jar"),
                entry_name: "com/acme/BillingClient.class".to_owned(),
            },
        };
        let snapshot = Arc::new(JvmIndexSnapshot::from_units(&[ParsedClassUnit {
            ty: snap_type,
            members: vec![],
        }]));

        let backend = HoverDocBackend::with_jdk_index(jdk_index).with_dependency_index(dep_index);
        backend.attach_snapshot(snapshot);

        let app_rel = PathBuf::from("src/App.java");
        let app_src = "\
package demo;
import java.util.List;
import org.springframework.data.repository.CrudRepository;
import com.acme.BillingClient;
public class App {
    void test(List<String> items, CrudRepository<String, Long> repo, BillingClient client) {
        items.add(\"x\");
    }
}
";

        runtime.block_on(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let sink = hover_doc_sink_with_backend(Handle::current(), tx, backend);

            // 1. JDK `List` -> `java.base`, generic `<E> extends Collection<E>`.
            sink(HoverDocRequest {
                request_id: 1,
                project_root: Some(root.clone()),
                source_path: app_rel.clone(),
                source_text: app_src.to_owned(),
                cursor_byte: app_src.find("List<String>").unwrap(),
                trigger: HoverDocTrigger::MouseHover,
                open_buffers: vec![],
                workspace_files: vec![],
            });
            let ev1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev1 {
                AppEvent::HoverDocResolved {
                    request_id: 1,
                    outcome,
                } => match *outcome {
                    HoverDocOutcome::Ready {
                        doc,
                        is_final: true,
                        ..
                    } => {
                        assert_eq!(doc.package_or_container.as_deref(), Some("java.util"));
                        assert_eq!(
                            doc.signature,
                            "public interface List<E> extends Collection<E>"
                        );
                        assert_eq!(
                            doc.origin,
                            Some(HoverDocOrigin::JdkModule {
                                module_name: "java.base".to_owned()
                            })
                        );
                    }
                    other => panic!("unexpected JDK hover outcome: {other:?}"),
                },
                other => panic!("unexpected JDK hover event: {other:?}"),
            }

            // 2. Method `items.add` -> `java.util.List`.
            sink(HoverDocRequest {
                request_id: 2,
                project_root: Some(root.clone()),
                source_path: app_rel.clone(),
                source_text: app_src.to_owned(),
                cursor_byte: app_src.find("add(\"x\")").unwrap(),
                trigger: HoverDocTrigger::Shortcut,
                open_buffers: vec![],
                workspace_files: vec![],
            });
            let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev2 {
                AppEvent::HoverDocResolved {
                    request_id: 2,
                    outcome,
                } => match *outcome {
                    HoverDocOutcome::Ready {
                        doc,
                        is_final: true,
                        ..
                    } => {
                        assert_eq!(doc.kind, HoverSymbolKind::Method);
                        assert_eq!(doc.package_or_container.as_deref(), Some("java.util.List"));
                        assert!(doc.signature.contains("add("));
                    }
                    other => panic!("unexpected member hover outcome: {other:?}"),
                },
                other => panic!("unexpected member hover event: {other:?}"),
            }

            // 3. Dependency JAR `CrudRepository` -> `spring-data-commons-3.2.0.jar`.
            sink(HoverDocRequest {
                request_id: 3,
                project_root: Some(root.clone()),
                source_path: app_rel.clone(),
                source_text: app_src.to_owned(),
                cursor_byte: app_src.find("CrudRepository<").unwrap(),
                trigger: HoverDocTrigger::MouseHover,
                open_buffers: vec![],
                workspace_files: vec![],
            });
            let ev3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev3 {
                AppEvent::HoverDocResolved {
                    request_id: 3,
                    outcome,
                } => match *outcome {
                    HoverDocOutcome::Ready {
                        doc,
                        is_final: true,
                        ..
                    } => {
                        assert_eq!(
                            doc.package_or_container.as_deref(),
                            Some("org.springframework.data.repository")
                        );
                        assert_eq!(
                            doc.origin,
                            Some(HoverDocOrigin::JarArchive {
                                jar_name: "spring-data-commons-3.2.0.jar".to_owned()
                            })
                        );
                    }
                    other => panic!("unexpected JAR hover outcome: {other:?}"),
                },
                other => panic!("unexpected JAR hover event: {other:?}"),
            }

            // 4. Snapshot `BillingClient`.
            sink(HoverDocRequest {
                request_id: 4,
                project_root: Some(root.clone()),
                source_path: app_rel,
                source_text: app_src.to_owned(),
                cursor_byte: app_src.find("BillingClient client").unwrap(),
                trigger: HoverDocTrigger::MouseHover,
                open_buffers: vec![],
                workspace_files: vec![],
            });
            let ev4 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev4 {
                AppEvent::HoverDocResolved {
                    request_id: 4,
                    outcome,
                } => match *outcome {
                    HoverDocOutcome::Ready {
                        doc,
                        is_final: true,
                        ..
                    } => {
                        assert_eq!(doc.package_or_container.as_deref(), Some("com.acme"));
                        assert_eq!(doc.signature, "public final class BillingClient");
                    }
                    other => panic!("unexpected snapshot hover outcome: {other:?}"),
                },
                other => panic!("unexpected snapshot hover event: {other:?}"),
            }
        });
    }

    async fn read_lsp_frame(reader: &mut BufReader<tokio::io::DuplexStream>) -> serde_json::Value {
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            assert!(n > 0, "EOF reading LSP frame header");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some(val) = trimmed.strip_prefix("Content-Length:") {
                content_length = val.trim().parse::<usize>().unwrap();
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    async fn write_lsp_frame(writer: &mut tokio::io::DuplexStream, value: &serde_json::Value) {
        let bytes = serde_json::to_vec(value).unwrap();
        let header = format!("Content-Length: {}\r\n\r\n", bytes.len());
        writer.write_all(header.as_bytes()).await.unwrap();
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
    }

    fn spawn_mock_hover_server(
        server_read: tokio::io::DuplexStream,
        mut server_write: tokio::io::DuplexStream,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            loop {
                let msg = read_lsp_frame(&mut reader).await;
                let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
                let Some(id) = msg.get("id").cloned() else {
                    continue;
                };
                let result = match method {
                    "initialize" => serde_json::json!({
                        "capabilities": { "hoverProvider": true }
                    }),
                    "textDocument/hover" => serde_json::json!({
                        "contents": {
                            "kind": "markdown",
                            "value": "```java\npublic interface List<E>\n```\nAn ordered collection (sequence).\n\n**Returns:**\nnever null"
                        }
                    }),
                    _ => serde_json::Value::Null,
                };
                write_lsp_frame(
                    &mut server_write,
                    &serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                )
                .await;
                if method == "shutdown" {
                    break;
                }
            }
        })
    }

    #[test]
    fn level2_lsp_hover_enriches_level15_card() {
        let runtime = build_io_runtime().expect("runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let list_bytes = build_class_bytes(
            "java/util/List",
            "java/lang/Object",
            0x0601,
            Some("<E:Ljava/lang/Object;>Ljava/lang/Object;Ljava/util/Collection<TE;>;"),
            &[],
            &[],
        );
        write_jmod(
            &root.join("jdk/jmods/java.base.jmod"),
            &[("classes/java/util/List.class", &list_bytes)],
        );
        let jdk_index = Arc::new(JdkOnDemandIndex::from_jdk_home(&root.join("jdk")));
        let backend = HoverDocBackend::with_jdk_index(jdk_index);

        let app_rel = PathBuf::from("src/App.java");
        let app_abs = root.join(&app_rel);
        std::fs::create_dir_all(app_abs.parent().unwrap()).unwrap();
        let app_src = "import java.util.List;\npublic class App { List<String> xs; }\n";
        std::fs::write(&app_abs, app_src).unwrap();

        runtime.block_on(async {
            let (client_read, server_write) = tokio::io::duplex(64 * 1024);
            let (server_read, client_write) = tokio::io::duplex(64 * 1024);
            let server_task = spawn_mock_hover_server(server_read, server_write);

            let client = Arc::new(
                JdtlsClient::start_with_streams(
                    client_read,
                    client_write,
                    ClientRuntimeConfig::new(&root),
                )
                .await
                .expect("client start"),
            );
            let mut events = client.subscribe_events();
            while let Ok(ev) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
                if matches!(
                    ev,
                    Ok(LspEvent::StateChanged {
                        current: LspLifecycleState::Ready,
                        ..
                    })
                ) {
                    break;
                }
            }

            backend.attach_lsp_client(Arc::clone(&client));
            let (tx, mut rx) = mpsc::unbounded_channel();
            let sink = hover_doc_sink_with_backend(Handle::current(), tx, backend);

            sink(HoverDocRequest {
                request_id: 11,
                project_root: Some(root.clone()),
                source_path: app_rel,
                source_text: app_src.to_owned(),
                cursor_byte: app_src.rfind("List<String>").unwrap(),
                trigger: HoverDocTrigger::MouseHover,
                open_buffers: vec![],
                workspace_files: vec![],
            });

            // Phase 1: immediate Level-1.5 response (`is_final: false`).
            let ev1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev1 {
                AppEvent::HoverDocResolved {
                    request_id: 11,
                    outcome,
                } => match *outcome {
                    HoverDocOutcome::Ready {
                        doc,
                        is_final: false,
                        ..
                    } => {
                        assert_eq!(
                            doc.signature,
                            "public interface List<E> extends Collection<E>"
                        );
                        assert!(doc.javadoc.is_none());
                    }
                    other => panic!("unexpected Level-1.5 hover outcome: {other:?}"),
                },
                other => panic!("unexpected Level-1.5 hover event: {other:?}"),
            }

            // Phase 2: Level-2 LSP Markdown enrichment (`is_final: true`).
            let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev2 {
                AppEvent::HoverDocResolved {
                    request_id: 11,
                    outcome,
                } => match *outcome {
                    HoverDocOutcome::Ready {
                        doc,
                        is_final: true,
                        ..
                    } => {
                        let jdoc = doc.javadoc.expect("LSP javadoc");
                        assert_eq!(jdoc.summary, "An ordered collection (sequence).");
                        assert_eq!(jdoc.returns.as_deref(), Some("never null"));
                    }
                    other => panic!("unexpected LSP hover outcome: {other:?}"),
                },
                other => panic!("unexpected LSP hover event: {other:?}"),
            }

            drop(client.shutdown_graceful(Duration::from_secs(1)).await);
            server_task.abort();
        });
    }
}
