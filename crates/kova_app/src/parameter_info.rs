//! Host side of Parameter Info (`KOVA-077`):
//!
//! - **Level 1 (`< 15 ms`):** instant call-site extraction and local/workspace/`jdk_fallback`
//!   overload resolution via `kova_core::parameter_info`.
//! - **Level 1.5 (Zero-`jdt.ls` external lookup):** resolves external JDK `.jmod` / `rt.jar`
//!   methods and constructors (with named parameters from `lib/src.zip`), dependency `.jar`, and
//!   [`JvmIndexSnapshot`] types immediately.
//! - **Level 2 (`jdt.ls`):** asynchronous `textDocument/signatureHelp` (`600 ms` timeout) for Java
//!   files, merged cleanly into an already open tooltip or displayed when Level 1/1.5 had no match.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use kova_buffer::{Buffer, BufferSnapshot};
use kova_config::KovaPaths;
use kova_core::completion::jdk_fallback::lookup_jdk_fallback;
use kova_core::completion::{ReceiverAccessKind, ReceiverTarget};
use kova_core::navigation::SourceLanguageKind;
use kova_core::parameter_info::{
    CallSiteContext, ParameterInfoSignature, extract_call_site, parse_signature_params,
    parse_signature_params_with_flags, resolve_call_receiver_target,
    resolve_local_parameter_info_with_options,
};
use kova_jvm_index::{
    BytecodeScanOptions, DependencyArchiveConfig, DependencyArchiveIndex, JdkOnDemandIndex,
    JvmCompletionMember, JvmIndexSnapshot, JvmSourceOrigin, JvmSymbolKind, parse_class_bytes,
};
use kova_lsp_dap::lsp::features::{SignatureHelpInfo, signature_help};
use kova_lsp_dap::lsp::{JdtlsClient, LspLifecycleState, path_to_lsp_uri};
use kova_toolchain::{JdkDiscoveryRoots, discover_jdks};
use kova_ui::{ParameterInfoOutcome, ParameterInfoRequest, ParameterInfoSink};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::AppEvent;
use crate::definition::utf16_point_at_byte;

/// Timeout applied to asynchronous Level-2 `textDocument/signatureHelp` queries (`KOVA-077`).
const LSP_PARAMETER_INFO_TIMEOUT: Duration = Duration::from_millis(600);

/// Host backend maintaining the on-demand JDK index, optional workspace [`JvmIndexSnapshot`],
/// dependency `.jar` indexes, and optional active [`JdtlsClient`].
#[derive(Clone, Default)]
pub struct ParameterInfoBackend {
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

static HOST_PARAM_INFO_DEP_INDEXES: OnceLock<
    Mutex<HashMap<Option<PathBuf>, Arc<DependencyArchiveIndex>>>,
> = OnceLock::new();

impl std::fmt::Debug for ParameterInfoBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParameterInfoBackend")
            .finish_non_exhaustive()
    }
}

impl ParameterInfoBackend {
    /// Creates a lazy Parameter Info backend that discovers local JDKs on first use.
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

    /// Uses `index` for dependency `.jar` bytecode lookups (`KOVA-077`).
    #[must_use]
    pub fn with_dependency_index(mut self, index: Arc<DependencyArchiveIndex>) -> Self {
        self.dependencies = DependencySource::Explicit(index);
        self
    }

    /// Attaches an active [`JdtlsClient`] for asynchronous Level-2 Java `signatureHelp`.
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

    fn current_snapshot(&self) -> Option<Arc<JvmIndexSnapshot>> {
        self.workspace_snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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
                let map = HOST_PARAM_INFO_DEP_INDEXES.get_or_init(|| Mutex::new(HashMap::new()));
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
                        .name("kova-paraminfo-deps".to_owned())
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

/// Creates the default [`ParameterInfoSink`] installed on [`kova_ui::WorkspaceShell`].
#[must_use]
pub fn parameter_info_sink(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
) -> ParameterInfoSink {
    parameter_info_sink_with_backend(runtime, events, ParameterInfoBackend::new())
}

/// Creates a [`ParameterInfoSink`] backed by an explicit [`ParameterInfoBackend`].
#[must_use]
pub fn parameter_info_sink_with_backend(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
    backend: ParameterInfoBackend,
) -> ParameterInfoSink {
    Arc::new(move |request: ParameterInfoRequest| {
        let events = events.clone();
        let backend = backend.clone();
        runtime.spawn(async move {
            resolve_and_emit(request, backend, events).await;
        });
    })
}

async fn resolve_and_emit(
    request: ParameterInfoRequest,
    backend: ParameterInfoBackend,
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

    let Ok((outcome1, call_site_opt, snapshot)) = offline else {
        drop(events.send(AppEvent::ParameterInfoResolved {
            request_id,
            outcome: ParameterInfoOutcome::Empty { is_final: !has_lsp },
        }));
        return;
    };

    let should_emit_immediate = matches!(outcome1, ParameterInfoOutcome::Ready { .. }) || !has_lsp;
    if should_emit_immediate {
        drop(events.send(AppEvent::ParameterInfoResolved {
            request_id,
            outcome: outcome1,
        }));
    }

    let Some(client) = lsp_client else {
        return;
    };
    let Some(call_site) = call_site_opt else {
        drop(events.send(AppEvent::ParameterInfoResolved {
            request_id,
            outcome: ParameterInfoOutcome::Empty { is_final: true },
        }));
        return;
    };

    let abs_source = match (&request.project_root, &request.source_path) {
        (Some(root), rel) if rel.is_relative() => root.join(rel),
        (_, path) => path.clone(),
    };
    let Ok(uri) = path_to_lsp_uri(&abs_source) else {
        drop(events.send(AppEvent::ParameterInfoResolved {
            request_id,
            outcome: ParameterInfoOutcome::Empty { is_final: true },
        }));
        return;
    };

    let pos = utf16_point_at_byte(&snapshot, request.cursor_byte);
    let lsp_outcome = match tokio::time::timeout(
        LSP_PARAMETER_INFO_TIMEOUT,
        signature_help(&client, uri.as_str(), pos),
    )
    .await
    {
        Ok(Ok(Some(help))) => outcome_from_lsp(&call_site, &help),
        _ => ParameterInfoOutcome::Empty { is_final: true },
    };

    drop(events.send(AppEvent::ParameterInfoResolved {
        request_id,
        outcome: lsp_outcome,
    }));
}

fn outcome_from_lsp(call_site: &CallSiteContext, help: &SignatureHelpInfo) -> ParameterInfoOutcome {
    let mut signatures = Vec::with_capacity(help.signatures.len());
    for entry in &help.signatures {
        if !entry.parameters.is_empty() {
            let labels: Vec<String> = entry.parameters.iter().map(|p| p.label.clone()).collect();
            signatures.push(ParameterInfoSignature::from_param_labels(&labels, false));
        } else if let Some(open) = entry.label.find('(')
            && let Some(close) = entry.label.rfind(')')
            && close >= open
        {
            signatures.push(parse_signature_params(&entry.label[open..=close]));
        }
    }
    if signatures.is_empty() {
        return ParameterInfoOutcome::Empty { is_final: true };
    }
    let active_signature = help
        .active_signature
        .and_then(|idx| usize::try_from(idx).ok())
        .map(|idx| idx.min(signatures.len() - 1));
    let active_param_index = help
        .active_parameter
        .and_then(|idx| usize::try_from(idx).ok())
        .unwrap_or(call_site.active_param_index);

    ParameterInfoOutcome::Ready {
        open_paren_byte: call_site.open_paren_byte,
        close_paren_byte: call_site.close_paren_byte,
        active_param_index,
        signatures,
        active_signature,
        is_final: true,
    }
}

fn resolve_offline(
    request: &ParameterInfoRequest,
    backend: &ParameterInfoBackend,
    language: SourceLanguageKind,
    has_lsp: bool,
) -> (
    ParameterInfoOutcome,
    Option<CallSiteContext>,
    BufferSnapshot,
) {
    let buffer = Buffer::from_text(&request.source_text);
    let snapshot = buffer.snapshot();
    let Some(call_site) = extract_call_site(&snapshot, &request.source_path, request.cursor_byte)
    else {
        return (
            ParameterInfoOutcome::Empty { is_final: !has_lsp },
            None,
            snapshot,
        );
    };

    let jdk = backend.get_or_init_jdk();
    let jvm_snapshot = backend.current_snapshot();
    let deps = backend.dependency_index_for(request.project_root.as_deref());
    let field_resolver =
        |fqcn: &str, field: &str| jdk.resolve_field_type(fqcn, field, jvm_snapshot.as_deref());

    let mut signatures = resolve_local_parameter_info_with_options(
        &call_site,
        &request.source_text,
        &request.open_buffers,
        request.project_root.as_deref(),
        &request.workspace_files,
        !jdk.has_archives(),
        Some(&field_resolver),
    );

    if matches!(
        language,
        SourceLanguageKind::Java | SourceLanguageKind::Kotlin
    ) {
        let external = resolve_level15_signatures(
            &call_site,
            request,
            &jdk,
            jvm_snapshot.as_deref(),
            deps.as_deref(),
        );
        merge_unique_signatures(&mut signatures, external);
    }

    let outcome = if signatures.is_empty() {
        ParameterInfoOutcome::Empty { is_final: !has_lsp }
    } else {
        ParameterInfoOutcome::Ready {
            open_paren_byte: call_site.open_paren_byte,
            close_paren_byte: call_site.close_paren_byte,
            active_param_index: call_site.active_param_index,
            signatures,
            active_signature: Some(0),
            is_final: !has_lsp,
        }
    };
    (outcome, Some(call_site), snapshot)
}

fn resolve_level15_signatures(
    ctx: &CallSiteContext,
    request: &ParameterInfoRequest,
    jdk: &JdkOnDemandIndex,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    deps: Option<&DependencyArchiveIndex>,
) -> Vec<ParameterInfoSignature> {
    if ctx.is_constructor {
        return resolve_external_constructors(ctx, jdk, jvm_snapshot, deps);
    }

    if let Some(target) = resolve_call_receiver_target(
        ctx,
        &request.source_text,
        &request.open_buffers,
        request.project_root.as_deref(),
        &request.workspace_files,
    ) {
        match target {
            ReceiverTarget::JdkType { fqcn, access } => {
                let static_only = access == ReceiverAccessKind::StaticType;
                let members = jdk.collect_members(&fqcn, static_only, jvm_snapshot);
                let mut sigs =
                    members_to_signatures(&members, &ctx.call_name, JvmSymbolKind::Method);
                if sigs.is_empty() {
                    sigs = fallback_method_signatures(&fqcn, &ctx.call_name, static_only);
                }
                return sigs;
            }
            ReceiverTarget::ProjectType { type_name, access } => {
                let static_only = access == ReceiverAccessKind::StaticType;
                return resolve_external_type_methods(
                    ctx,
                    &type_name,
                    static_only,
                    jdk,
                    jvm_snapshot,
                    deps,
                );
            }
            _ => {}
        }
    }

    // Unqualified static-imported JDK/library methods.
    if ctx.qualifier.is_none() {
        let mut out = Vec::new();
        for imp in &ctx.imports {
            if !imp.is_static {
                continue;
            }
            let owner = if imp.symbol.as_deref() == Some(ctx.call_name.as_str()) {
                imp.path.rsplit_once('.').map(|(o, _)| o.to_owned())
            } else if imp.is_wildcard {
                Some(imp.path.trim_end_matches(".*").to_owned())
            } else {
                None
            };
            if let Some(fqcn) = owner {
                let members = jdk.collect_members(&fqcn, true, jvm_snapshot);
                merge_unique_signatures(
                    &mut out,
                    members_to_signatures(&members, &ctx.call_name, JvmSymbolKind::Method),
                );
            }
        }
        return out;
    }

    Vec::new()
}

fn resolve_external_type_methods(
    ctx: &CallSiteContext,
    type_name: &str,
    static_only: bool,
    jdk: &JdkOnDemandIndex,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    deps: Option<&DependencyArchiveIndex>,
) -> Vec<ParameterInfoSignature> {
    let Some(fqcn) = resolve_candidate_fqcn(ctx, type_name, jdk, jvm_snapshot, deps) else {
        return Vec::new();
    };
    let jdk_members = jdk.collect_members(&fqcn, static_only, jvm_snapshot);
    if !jdk_members.is_empty() {
        return members_to_signatures(&jdk_members, &ctx.call_name, JvmSymbolKind::Method);
    }
    let Some(dep_snap) = build_dependency_snapshot(&fqcn, deps) else {
        return Vec::new();
    };
    let dep_members = jdk.collect_members(&fqcn, static_only, Some(&dep_snap));
    members_to_signatures(&dep_members, &ctx.call_name, JvmSymbolKind::Method)
}

fn resolve_external_constructors(
    ctx: &CallSiteContext,
    jdk: &JdkOnDemandIndex,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    deps: Option<&DependencyArchiveIndex>,
) -> Vec<ParameterInfoSignature> {
    let fqcns = constructor_fqcn_candidates(ctx, jdk, jvm_snapshot, deps);
    for fqcn in fqcns {
        let ctors = jdk.collect_constructors(&fqcn, jvm_snapshot);
        if !ctors.is_empty() {
            return members_to_signatures(&ctors, &ctx.call_name, JvmSymbolKind::Constructor);
        }
        if let Some(dep_snap) = build_dependency_snapshot(&fqcn, deps) {
            let dep_ctors = jdk.collect_constructors(&fqcn, Some(&dep_snap));
            if !dep_ctors.is_empty() {
                return members_to_signatures(
                    &dep_ctors,
                    &ctx.call_name,
                    JvmSymbolKind::Constructor,
                );
            }
        }
    }
    Vec::new()
}

fn constructor_fqcn_candidates(
    ctx: &CallSiteContext,
    jdk: &JdkOnDemandIndex,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    deps: Option<&DependencyArchiveIndex>,
) -> Vec<String> {
    if let Some(qual) = ctx.qualifier.as_deref()
        && !qual.is_empty()
    {
        return vec![format!("{qual}.{}", ctx.call_name)];
    }
    resolve_candidate_fqcn(ctx, &ctx.call_name, jdk, jvm_snapshot, deps)
        .into_iter()
        .collect()
}

fn resolve_candidate_fqcn(
    ctx: &CallSiteContext,
    type_name: &str,
    jdk: &JdkOnDemandIndex,
    jvm_snapshot: Option<&JvmIndexSnapshot>,
    deps: Option<&DependencyArchiveIndex>,
) -> Option<String> {
    if let Some(imp) = ctx
        .imports
        .iter()
        .find(|imp| !imp.is_static && imp.local_name() == Some(type_name))
    {
        return Some(imp.path.clone());
    }
    if let Some(snap) = jvm_snapshot
        && let Some(hit) = snap.types().iter().find(|t| t.simple_name == type_name)
    {
        return Some(hit.fqcn.clone());
    }
    let java_lang = format!("java.lang.{type_name}");
    if jdk.type_names().any(|n| n == java_lang) {
        return Some(java_lang);
    }
    for imp in &ctx.imports {
        if imp.is_wildcard && !imp.is_static {
            let cand = format!("{}.{type_name}", imp.path.trim_end_matches(".*"));
            if jdk.type_names().any(|n| n == cand)
                || deps
                    .filter(|d| d.is_warm())
                    .is_some_and(|d| d.type_names().iter().any(|n| n == &cand))
            {
                return Some(cand);
            }
        }
    }
    if let Some(pkg) = ctx.package_name.as_deref() {
        let same_pkg = format!("{pkg}.{type_name}");
        if jdk.type_names().any(|n| n == same_pkg)
            || deps
                .filter(|d| d.is_warm())
                .is_some_and(|d| d.type_names().iter().any(|n| n == &same_pkg))
        {
            return Some(same_pkg);
        }
    }
    None
}

fn build_dependency_snapshot(
    fqcn: &str,
    deps: Option<&DependencyArchiveIndex>,
) -> Option<JvmIndexSnapshot> {
    let deps = deps.filter(|d| d.is_warm())?;
    let opts = BytecodeScanOptions {
        include_members: true,
        include_private_members: false,
        include_package_private_classes: true,
        ..BytecodeScanOptions::default()
    };
    let mut units = Vec::new();
    let mut next = Some(fqcn.to_owned());
    while let Some(current) = next.take() {
        if units.len() >= 8 {
            break;
        }
        let Some(located) = deps.locate_class_bytes(&current) else {
            break;
        };
        let origin = JvmSourceOrigin::JarEntry {
            jar_path: located.archive_path,
            entry_name: located.entry_name,
        };
        let Ok(Some(unit)) = parse_class_bytes(&located.bytes, origin, &opts) else {
            break;
        };
        next.clone_from(&unit.ty.super_fqcn);
        units.push(unit);
    }
    (!units.is_empty()).then(|| JvmIndexSnapshot::from_units(&units))
}

fn members_to_signatures(
    members: &[JvmCompletionMember],
    call_name: &str,
    kind: JvmSymbolKind,
) -> Vec<ParameterInfoSignature> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for member in members {
        if member.kind != kind || (kind == JvmSymbolKind::Method && member.name != call_name) {
            continue;
        }
        let raw_params = member.params_signature.as_deref().unwrap_or("()");
        let sig = parse_signature_params_with_flags(raw_params, member.is_deprecated);
        if seen.insert(sig.display.clone()) {
            out.push(sig);
        }
    }
    out
}

fn fallback_method_signatures(
    fqcn: &str,
    call_name: &str,
    static_only: bool,
) -> Vec<ParameterInfoSignature> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for prop in lookup_jdk_fallback(fqcn, static_only, false) {
        if prop.label == call_name && prop.is_callable {
            let raw_params = prop.params_signature.as_deref().unwrap_or("()");
            let sig = parse_signature_params_with_flags(raw_params, prop.is_deprecated);
            if seen.insert(sig.display.clone()) {
                out.push(sig);
            }
        }
    }
    out
}

fn merge_unique_signatures(
    target: &mut Vec<ParameterInfoSignature>,
    incoming: Vec<ParameterInfoSignature>,
) {
    let mut seen: HashSet<String> = target.iter().map(|s| s.display.clone()).collect();
    for sig in incoming {
        if seen.insert(sig.display.clone()) {
            target.push(sig);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        clippy::too_many_lines,
        reason = "integration tests set up mock archives/LSP streams and assert on payloads"
    )]

    use std::io::Write as _;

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

    fn build_class_bytes(
        internal_name: &str,
        super_internal: &str,
        access_flags: u16,
        methods: &[(&str, &str, u16)],
    ) -> Vec<u8> {
        let mut cp: Vec<Vec<u8>> = Vec::new();
        let this_idx = cp_add_class(&mut cp, internal_name);
        let super_idx = cp_add_class(&mut cp, super_internal);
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
        out.extend_from_slice(&0u16.to_be_bytes()); // fields
        out.extend_from_slice(&u16::try_from(method_entries.len()).unwrap().to_be_bytes());
        for (n, d, flags) in method_entries {
            out.extend_from_slice(&flags.to_be_bytes());
            out.extend_from_slice(&n.to_be_bytes());
            out.extend_from_slice(&d.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
        }
        out.extend_from_slice(&0u16.to_be_bytes()); // attributes
        out
    }

    fn write_jmod(path: &Path, entries: &[(&str, &[u8])]) {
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

    fn write_src_zip(path: &Path, entries: &[(&str, &str)]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        for (name, text) in entries {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn resolves_objects_compare_and_non_null_with_jdk_fallback() {
        let runtime = build_io_runtime().expect("runtime");
        let backend = ParameterInfoBackend::with_jdk_index(Arc::new(JdkOnDemandIndex::empty()));
        let src = "\
package demo;
import java.util.Objects;
public class App {
    void m() {
        Objects.compare(a, );
        Objects.nonNull();
    }
}
";
        let rel = PathBuf::from("src/App.java");
        runtime.block_on(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let sink = parameter_info_sink_with_backend(Handle::current(), tx, backend);

            sink(ParameterInfoRequest {
                request_id: 1,
                project_root: None,
                source_path: rel.clone(),
                source_text: src.to_owned(),
                cursor_byte: src.find(");").unwrap(),
                open_buffers: vec![],
                workspace_files: vec![],
            });
            let ev1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev1 {
                AppEvent::ParameterInfoResolved {
                    request_id: 1,
                    outcome:
                        ParameterInfoOutcome::Ready {
                            active_param_index,
                            signatures,
                            is_final: true,
                            ..
                        },
                } => {
                    assert_eq!(active_param_index, 1);
                    assert_eq!(signatures.len(), 1);
                    assert_eq!(signatures[0].display, "T a, T b, Comparator<? super T> c");
                }
                other => panic!("unexpected outcome for Objects.compare: {other:?}"),
            }

            sink(ParameterInfoRequest {
                request_id: 2,
                project_root: None,
                source_path: rel,
                source_text: src.to_owned(),
                cursor_byte: src.find("nonNull(").unwrap() + "nonNull(".len(),
                open_buffers: vec![],
                workspace_files: vec![],
            });
            let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev2 {
                AppEvent::ParameterInfoResolved {
                    request_id: 2,
                    outcome:
                        ParameterInfoOutcome::Ready {
                            active_param_index,
                            signatures,
                            is_final: true,
                            ..
                        },
                } => {
                    assert_eq!(active_param_index, 0);
                    assert_eq!(signatures[0].display, "Object obj");
                }
                other => panic!("unexpected outcome for Objects.nonNull: {other:?}"),
            }
        });
    }

    #[test]
    fn resolves_jmod_overloads_and_constructors_with_src_zip_param_names() {
        let runtime = build_io_runtime().expect("runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();

        let objects_bytes = build_class_bytes(
            "java/util/Objects",
            "java/lang/Object",
            0x0011, // ACC_PUBLIC | ACC_FINAL
            &[
                (
                    "requireNonNull",
                    "(Ljava/lang/Object;)Ljava/lang/Object;",
                    0x0009,
                ),
                (
                    "requireNonNull",
                    "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/Object;",
                    0x0009,
                ),
            ],
        );
        let list_bytes = build_class_bytes(
            "java/util/ArrayList",
            "java/lang/Object",
            0x0001,
            &[("<init>", "()V", 0x0001), ("<init>", "(I)V", 0x0001)],
        );
        write_jmod(
            &root.join("jdk/jmods/java.base.jmod"),
            &[
                ("classes/java/util/Objects.class", &objects_bytes),
                ("classes/java/util/ArrayList.class", &list_bytes),
            ],
        );
        write_src_zip(
            &root.join("jdk/lib/src.zip"),
            &[
                (
                    "java.base/java/util/Objects.java",
                    "package java.util;\npublic final class Objects {\n  public static <T> T requireNonNull(T obj) { return obj; }\n  public static <T> T requireNonNull(T obj, String message) { return obj; }\n}\n",
                ),
                (
                    "java.base/java/util/ArrayList.java",
                    "package java.util;\npublic class ArrayList<E> {\n  public ArrayList() {}\n  public ArrayList(int initialCapacity) {}\n}\n",
                ),
            ],
        );

        let jdk_index = Arc::new(JdkOnDemandIndex::from_jdk_home(&root.join("jdk")));
        let backend = ParameterInfoBackend::with_jdk_index(jdk_index);
        let src = "\
import java.util.Objects;
import java.util.ArrayList;
public class App {
    void m() {
        Objects.requireNonNull(x, );
        new ArrayList<>(10);
    }
}
";
        let rel = PathBuf::from("src/App.java");

        runtime.block_on(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let sink = parameter_info_sink_with_backend(Handle::current(), tx, backend);

            sink(ParameterInfoRequest {
                request_id: 1,
                project_root: Some(root.clone()),
                source_path: rel.clone(),
                source_text: src.to_owned(),
                cursor_byte: src.find(");").unwrap(),
                open_buffers: vec![],
                workspace_files: vec![],
            });
            let ev1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev1 {
                AppEvent::ParameterInfoResolved {
                    request_id: 1,
                    outcome: ParameterInfoOutcome::Ready { signatures, .. },
                } => {
                    let displays: Vec<&str> =
                        signatures.iter().map(|s| s.display.as_str()).collect();
                    assert_eq!(displays, vec!["T obj", "T obj, String message"]);
                }
                other => panic!("unexpected .jmod method outcome: {other:?}"),
            }

            sink(ParameterInfoRequest {
                request_id: 2,
                project_root: Some(root),
                source_path: rel,
                source_text: src.to_owned(),
                cursor_byte: src.find("10);").unwrap() + 1,
                open_buffers: vec![],
                workspace_files: vec![],
            });
            let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev2 {
                AppEvent::ParameterInfoResolved {
                    request_id: 2,
                    outcome: ParameterInfoOutcome::Ready { signatures, .. },
                } => {
                    let displays: Vec<&str> =
                        signatures.iter().map(|s| s.display.as_str()).collect();
                    assert_eq!(displays, vec!["<no parameters>", "int initialCapacity"]);
                }
                other => panic!("unexpected .jmod ctor outcome: {other:?}"),
            }
        });
    }

    async fn read_lsp_frame<R: tokio::io::AsyncRead + Unpin>(
        reader: &mut BufReader<R>,
    ) -> Option<serde_json::Value> {
        let mut content_length = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.ok()?;
            if n == 0 {
                return None;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_length = v.trim().parse::<usize>().ok();
            }
        }
        let len = content_length?;
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).await.ok()?;
        serde_json::from_slice(&body).ok()
    }

    async fn write_lsp_frame<W: tokio::io::AsyncWrite + Unpin>(
        writer: &mut W,
        payload: &serde_json::Value,
    ) {
        let body = serde_json::to_vec(payload).unwrap();
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        writer.write_all(header.as_bytes()).await.unwrap();
        writer.write_all(&body).await.unwrap();
        writer.flush().await.unwrap();
    }

    fn spawn_mock_signature_help_server<
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    >(
        server_read: R,
        mut server_write: W,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            while let Some(msg) = read_lsp_frame(&mut reader).await {
                let Some(id) = msg.get("id").cloned() else {
                    continue;
                };
                let method = msg
                    .get("method")
                    .and_then(|m| m.as_str())
                    .unwrap_or_default();
                let result = match method {
                    "initialize" => serde_json::json!({
                        "capabilities": {
                            "signatureHelpProvider": { "triggerCharacters": ["(", ","] }
                        }
                    }),
                    "textDocument/signatureHelp" => serde_json::json!({
                        "signatures": [
                            {
                                "label": "compare(String a, String b, Comparator<? super String> c) : int",
                                "parameters": [
                                    { "label": "String a" },
                                    { "label": "String b" },
                                    { "label": "Comparator<? super String> c" }
                                ]
                            }
                        ],
                        "activeSignature": 0,
                        "activeParameter": 1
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
    fn level2_lsp_signature_help_enriches_level1_response() {
        let runtime = build_io_runtime().expect("runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();

        let backend = ParameterInfoBackend::with_jdk_index(Arc::new(JdkOnDemandIndex::empty()));
        let app_rel = PathBuf::from("src/App.java");
        let app_abs = root.join(&app_rel);
        std::fs::create_dir_all(app_abs.parent().unwrap()).unwrap();
        let app_src = "import java.util.Objects;\npublic class App { void m() { Objects.compare(\"a\", ); } }\n";
        std::fs::write(&app_abs, app_src).unwrap();

        runtime.block_on(async {
            let (client_read, server_write) = tokio::io::duplex(64 * 1024);
            let (server_read, client_write) = tokio::io::duplex(64 * 1024);
            let server_task = spawn_mock_signature_help_server(server_read, server_write);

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
            let sink = parameter_info_sink_with_backend(Handle::current(), tx, backend);

            sink(ParameterInfoRequest {
                request_id: 9,
                project_root: Some(root.clone()),
                source_path: app_rel,
                source_text: app_src.to_owned(),
                cursor_byte: app_src.find(");").unwrap(),
                open_buffers: vec![],
                workspace_files: vec![],
            });

            // Phase 1: immediate Level-1 (`is_final: false`).
            let ev1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev1 {
                AppEvent::ParameterInfoResolved {
                    request_id: 9,
                    outcome:
                        ParameterInfoOutcome::Ready {
                            signatures,
                            is_final: false,
                            ..
                        },
                } => {
                    assert_eq!(signatures[0].display, "T a, T b, Comparator<? super T> c");
                }
                other => panic!("unexpected Level-1 outcome: {other:?}"),
            }

            // Phase 2: Level-2 LSP `signatureHelp` (`is_final: true`) with concrete `String` types.
            let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev2 {
                AppEvent::ParameterInfoResolved {
                    request_id: 9,
                    outcome:
                        ParameterInfoOutcome::Ready {
                            signatures,
                            active_param_index: 1,
                            is_final: true,
                            ..
                        },
                } => {
                    assert_eq!(
                        signatures[0].display,
                        "String a, String b, Comparator<? super String> c"
                    );
                }
                other => panic!("unexpected Level-2 outcome: {other:?}"),
            }

            drop(client.shutdown_graceful(Duration::from_secs(1)).await);
            server_task.abort();
        });
    }
}
