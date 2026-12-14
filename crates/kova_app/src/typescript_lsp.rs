//! Production host for TypeScript and Dart language-server sessions.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kova_buffer::Utf16Point;
use kova_core::completion::extract_completion_context;
use kova_lsp_dap::lsp::features::{CompletionTrigger, completion};
use kova_lsp_dap::lsp::{
    ClientRuntimeConfig, LanguageServerClient, LanguageServerKind, LspEvent, path_to_lsp_uri,
};
use kova_lsp_dap::manager::DEFAULT_SHUTDOWN_TIMEOUT;
use kova_ui::diagnostics::LspDiagnosticInput;
use kova_ui::{CompletionOutcome, CompletionRequest, DefinitionOutcome, DefinitionRequest};
use tokio::sync::{Mutex, mpsc, watch};

use crate::AppEvent;

type SessionKey = (PathBuf, LanguageServerKind);
type SessionMap = HashMap<SessionKey, Arc<LanguageSession>>;
type WakeOutcome = Option<Result<Arc<LanguageSession>, String>>;
type InFlightWakes = HashMap<SessionKey, watch::Receiver<WakeOutcome>>;

#[derive(Clone)]
/// Shared production service for JavaScript, TypeScript, and Dart project LSP sessions.
pub struct TypeScriptLanguageService {
    sessions: Arc<Mutex<SessionMap>>,
    in_flight: Arc<Mutex<InFlightWakes>>,
    unavailable_notices: Arc<Mutex<HashSet<(PathBuf, LanguageServerKind)>>>,
    omakase_ts_install_attempted: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<AppEvent>,
}

impl std::fmt::Debug for TypeScriptLanguageService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TypeScriptLanguageService")
            .finish_non_exhaustive()
    }
}

struct LanguageSession {
    client: Arc<LanguageServerClient>,
    documents: Mutex<HashMap<PathBuf, (i32, String)>>,
}

impl TypeScriptLanguageService {
    pub(crate) fn new(events: mpsc::UnboundedSender<AppEvent>) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            unavailable_notices: Arc::new(Mutex::new(HashSet::new())),
            omakase_ts_install_attempted: Arc::new(AtomicBool::new(false)),
            events,
        }
    }

    /// Gracefully hibernates all active TypeScript/Dart language server sessions for
    /// `project_root`, returning the number of sessions shut down.
    ///
    /// Subsequent [`Self::synchronize`] calls wake single-flight and replay all open documents.
    pub async fn hibernate_project(&self, project_root: &Path) -> usize {
        let removed: Vec<Arc<LanguageSession>> = {
            let mut sessions = self.sessions.lock().await;
            let keys: Vec<SessionKey> = sessions
                .keys()
                .filter(|(root, _)| root == project_root || root.starts_with(project_root))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| sessions.remove(&key))
                .collect()
        };
        let count = removed.len();
        for session in removed {
            drop(
                session
                    .client
                    .shutdown_graceful(DEFAULT_SHUTDOWN_TIMEOUT)
                    .await,
            );
        }
        count
    }

    /// Returns the active `(LanguageServerKind, Option<pid>)` pairs for `project_root`
    /// for isolated RAM accounting.
    pub async fn active_session_pids(
        &self,
        project_root: &Path,
    ) -> Vec<(LanguageServerKind, Option<u32>)> {
        let sessions = self.sessions.lock().await;
        sessions
            .iter()
            .filter(|((root, _), _)| root == project_root || root.starts_with(project_root))
            .map(|((_, kind), session)| (*kind, session.client.child_pid()))
            .collect()
    }

    /// Starts the selected server and keeps the editor's open snapshots synchronized.
    ///
    /// # Errors
    ///
    /// Returns an error when the file has no registered server, the server cannot be started,
    /// or document synchronization fails.
    pub async fn synchronize(
        &self,
        root: Option<&Path>,
        path: &Path,
        text: &str,
        open_buffers: &[(PathBuf, String)],
    ) -> Result<Arc<LanguageServerClient>, String> {
        let absolute_source = absolute_path(root, path);
        let project_root = root
            .map(Path::to_path_buf)
            .or_else(|| absolute_source.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| absolute_source.clone());
        let kind = LanguageServerKind::for_path(&absolute_source)
            .ok_or_else(|| "No language server is registered for this file type.".to_owned())?;
        let scoped_root = scoped_lsp_root(&project_root, &absolute_source, kind);
        let session = match self.session(&scoped_root, kind).await {
            Ok(session) => session,
            Err(error) => {
                self.notify_unavailable(&scoped_root, kind, &error).await;
                return Err(error);
            }
        };
        let mut documents: Vec<_> = open_buffers
            .iter()
            .filter(|(candidate, _)| {
                let abs = absolute_path(root, candidate);
                kind.supports_path(&abs) && abs.starts_with(&scoped_root)
            })
            .cloned()
            .collect();
        documents.retain(|(candidate, _)| candidate != path && candidate != &absolute_source);
        documents.push((path.to_path_buf(), text.to_owned()));
        let mut synced = session.documents.lock().await;
        let mut active_documents = HashSet::new();
        for (document_path, document_text) in documents {
            let absolute_document = absolute_path(root, &document_path);
            if !kind.supports_path(&absolute_document) {
                continue;
            }
            active_documents.insert(absolute_document.clone());
            let uri = path_to_lsp_uri(&absolute_document).map_err(|error| error.to_string())?;
            match synced.get_mut(&absolute_document) {
                Some((version, previous)) if previous != &document_text => {
                    *version = version.saturating_add(1);
                    session
                        .client
                        .notify(
                            "textDocument/didChange",
                            serde_json::json!({
                                "textDocument": { "uri": uri.as_str(), "version": *version },
                                "contentChanges": [{ "text": document_text }],
                            }),
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    *previous = document_text;
                }
                Some(_) => {}
                None => {
                    let language_id = kind.language_id(&absolute_document);
                    session
                        .client
                        .notify(
                            "textDocument/didOpen",
                            serde_json::json!({
                                "textDocument": {
                                    "uri": uri.as_str(),
                                    "languageId": language_id,
                                    "version": 1,
                                    "text": document_text,
                                }
                            }),
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    synced.insert(absolute_document, (1, document_text));
                }
            }
        }
        let removed_documents = documents_to_close(&synced, &active_documents);
        for document in removed_documents {
            let uri = path_to_lsp_uri(&document).map_err(|error| error.to_string())?;
            session
                .client
                .notify(
                    "textDocument/didClose",
                    serde_json::json!({ "textDocument": { "uri": uri.as_str() } }),
                )
                .await
                .map_err(|error| error.to_string())?;
            synced.remove(&document);
        }
        drop(synced);
        Ok(Arc::clone(&session.client))
    }

    async fn notify_unavailable(&self, root: &Path, kind: LanguageServerKind, error: &str) {
        let key = (root.to_path_buf(), kind);
        if self.unavailable_notices.lock().await.insert(key) {
            drop(
                self.events
                    .send(AppEvent::LanguageServerUnavailable(format!(
                        "{} language server could not start: {error}",
                        kind.label()
                    ))),
            );
        }
    }

    async fn session(
        &self,
        project_root: &Path,
        kind: LanguageServerKind,
    ) -> Result<Arc<LanguageSession>, String> {
        let key = (project_root.to_path_buf(), kind);
        if let Some(session) = self.sessions.lock().await.get(&key).cloned() {
            return Ok(session);
        }

        // Single-flight wake: concurrent callers for the same `(project_root, kind)` await
        // one launch task so cancelling a caller never strands others.
        let mut rx = {
            let mut in_flight = self.in_flight.lock().await;
            if let Some(existing) = in_flight.get(&key) {
                existing.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                in_flight.insert(key.clone(), rx.clone());
                let service = self.clone();
                let root = project_root.to_path_buf();
                let key_for_task = key.clone();
                tokio::spawn(async move {
                    let result = async {
                        let command = service.resolve_launch_command(&root, kind).await?;
                        let mut config = ClientRuntimeConfig::new(&root);
                        config.initialization_options = command.initialization_options;
                        let client = LanguageServerClient::start_with_command_env(
                            Path::new(&command.program),
                            &command.args,
                            &command.env,
                            config,
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                        let client = Arc::new(client);
                        let session = Arc::new(LanguageSession {
                            client: Arc::clone(&client),
                            documents: Mutex::new(HashMap::new()),
                        });
                        service.forward_diagnostics(client.subscribe_events());
                        service
                            .sessions
                            .lock()
                            .await
                            .insert(key_for_task.clone(), Arc::clone(&session));
                        service
                            .unavailable_notices
                            .lock()
                            .await
                            .remove(&key_for_task);
                        Ok(session)
                    }
                    .await;
                    service.in_flight.lock().await.remove(&key_for_task);
                    drop(tx.send(Some(result)));
                });
                rx
            }
        };

        loop {
            if let Some(result) = rx.borrow().clone() {
                return result;
            }
            if rx.changed().await.is_err() {
                return Err("language server wake task terminated unexpectedly".to_owned());
            }
        }
    }

    async fn resolve_launch_command(
        &self,
        root: &Path,
        kind: LanguageServerKind,
    ) -> Result<kova_lsp_dap::lsp::LanguageServerCommand, String> {
        match kind.command(root) {
            Ok(command) => Ok(command),
            Err(initial_error) if kind == LanguageServerKind::TypeScript => {
                if self
                    .omakase_ts_install_attempted
                    .swap(true, Ordering::AcqRel)
                {
                    return Err(initial_error);
                }
                let paths = kova_config::KovaPaths::resolve().map_err(|err| {
                    format!("{initial_error} (failed to resolve Kova cache paths: {err})")
                })?;
                kova_toolchain::ensure_omakase_ts_language_server(&paths, &[])
                    .await
                    .map_err(|err| {
                        format!(
                            "typescript-language-server was not found locally or globally, and Omakase auto-install failed: {err}"
                        )
                    })?;
                kind.command(root)
            }
            Err(error) => Err(error),
        }
    }

    fn forward_diagnostics(&self, mut events_rx: tokio::sync::broadcast::Receiver<LspEvent>) {
        let events = self.events.clone();
        tokio::spawn(async move {
            loop {
                let event = match events_rx.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                let LspEvent::DiagnosticsReceived {
                    uri,
                    version,
                    diagnostics_json,
                } = event
                else {
                    continue;
                };
                let Some(path) = uri
                    .parse::<lsp_types::Uri>()
                    .ok()
                    .and_then(|uri| kova_lsp_dap::lsp::lsp_uri_to_path(&uri))
                else {
                    continue;
                };
                let diagnostics =
                    serde_json::from_value::<Vec<lsp_types::Diagnostic>>(diagnostics_json)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|diagnostic| {
                            let severity = match diagnostic.severity {
                                Some(level) if level == lsp_types::DiagnosticSeverity::ERROR => {
                                    kova_core::diagnostics::DiagnosticSeverity::Error
                                }
                                Some(level) if level == lsp_types::DiagnosticSeverity::WARNING => {
                                    kova_core::diagnostics::DiagnosticSeverity::Warning
                                }
                                _ => kova_core::diagnostics::DiagnosticSeverity::Info,
                            };
                            LspDiagnosticInput {
                                range: kova_buffer::Utf16Range::new(
                                    Utf16Point::new(
                                        usize::try_from(diagnostic.range.start.line)
                                            .unwrap_or(usize::MAX),
                                        usize::try_from(diagnostic.range.start.character)
                                            .unwrap_or(usize::MAX),
                                    ),
                                    Utf16Point::new(
                                        usize::try_from(diagnostic.range.end.line)
                                            .unwrap_or(usize::MAX),
                                        usize::try_from(diagnostic.range.end.character)
                                            .unwrap_or(usize::MAX),
                                    ),
                                ),
                                severity,
                                code: diagnostic.code.map(|code| match code {
                                    lsp_types::NumberOrString::Number(number) => number.to_string(),
                                    lsp_types::NumberOrString::String(string) => string,
                                }),
                                message: diagnostic.message,
                            }
                        })
                        .collect();
                if events
                    .send(AppEvent::LspDiagnostics {
                        path,
                        version,
                        diagnostics,
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
    }

    /// Synchronizes the current editor snapshots and requests LSP completion proposals.
    pub async fn complete(&self, request: &CompletionRequest) -> Option<CompletionOutcome> {
        let client = self
            .synchronize(
                request.project_root.as_deref(),
                &request.source_path,
                &request.source_text,
                &request.open_buffers,
            )
            .await
            .ok()?;
        let path = absolute_path(request.project_root.as_deref(), &request.source_path);
        let uri = path_to_lsp_uri(&path).ok()?;
        let snapshot = kova_buffer::Buffer::from_text(&request.source_text).snapshot();
        let trigger_kind = request.trigger_kind;
        let context = extract_completion_context(
            &snapshot,
            &request.source_path,
            request.cursor_byte,
            trigger_kind,
        );
        let Some(context) = context else {
            return Some(CompletionOutcome::Empty { is_final: true });
        };
        let position = crate::definition::utf16_point_at_byte(&snapshot, request.cursor_byte);
        let trigger = match request.trigger_kind {
            kova_core::completion::CompletionTriggerKind::AutoChar(character) => {
                CompletionTrigger::TriggerCharacter(character)
            }
            _ => CompletionTrigger::Invoked,
        };
        let result = completion(&client, uri.as_str(), position, trigger)
            .await
            .ok()?;
        let proposals = result
            .candidates
            .iter()
            .map(|candidate| crate::completion::map_lsp_candidate(candidate, false))
            .collect();
        Some(CompletionOutcome::Ready {
            anchor_byte: context.anchor_byte,
            is_method_reference: context.is_method_reference,
            initial_prefix: context.prefix,
            proposals,
            is_final: true,
            is_incomplete: result.is_incomplete,
        })
    }

    /// Synchronizes the current editor snapshots and resolves the symbol through LSP definition.
    pub async fn definition(&self, request: &DefinitionRequest) -> DefinitionOutcome {
        let Some(symbol_name) = identifier_at_cursor(&request.source_text, request.cursor_byte)
        else {
            return DefinitionOutcome::NoSymbolAtCursor;
        };
        let Ok(client) = self
            .synchronize(
                request.project_root.as_deref(),
                &request.source_path,
                &request.source_text,
                &request.open_buffers,
            )
            .await
        else {
            return DefinitionOutcome::NotFound { symbol_name };
        };
        let path = absolute_path(request.project_root.as_deref(), &request.source_path);
        let Ok(uri) = path_to_lsp_uri(&path) else {
            return DefinitionOutcome::NotFound { symbol_name };
        };
        let snapshot = kova_buffer::Buffer::from_text(&request.source_text).snapshot();
        let pos = crate::definition::utf16_point_at_byte(&snapshot, request.cursor_byte);
        let response = client
            .request::<_, Option<lsp_types::GotoDefinitionResponse>>(
                "textDocument/definition",
                serde_json::json!({
                    "textDocument": { "uri": uri.as_str() },
                    "position": { "line": pos.row, "character": pos.column },
                }),
            )
            .await;
        let Ok(Some(response)) = response else {
            return DefinitionOutcome::NotFound { symbol_name };
        };
        let location = match response {
            lsp_types::GotoDefinitionResponse::Scalar(location) => Some(location),
            lsp_types::GotoDefinitionResponse::Array(locations) => locations.into_iter().next(),
            lsp_types::GotoDefinitionResponse::Link(links) => links
                .into_iter()
                .next()
                .map(|link| lsp_types::Location::new(link.target_uri, link.target_selection_range)),
        };
        let Some(location) = location else {
            return DefinitionOutcome::NotFound { symbol_name };
        };
        let Some(target_path) = kova_lsp_dap::lsp::lsp_uri_to_path(&location.uri) else {
            return DefinitionOutcome::NotFound { symbol_name };
        };
        let target = request
            .project_root
            .as_deref()
            .and_then(|root| target_path.strip_prefix(root).ok().map(Path::to_path_buf))
            .map_or_else(
                || {
                    let read_only = kova_ui::is_read_only_tree_path(&target_path);
                    kova_ui::DefinitionTargetKind::ExternalFile {
                        path: target_path,
                        read_only,
                    }
                },
                |rel_path| kova_ui::DefinitionTargetKind::WorkspaceFile { rel_path },
            );
        DefinitionOutcome::Found {
            target,
            line: usize::try_from(location.range.start.line)
                .unwrap_or(usize::MAX)
                .saturating_add(1),
            column: usize::try_from(location.range.start.character)
                .unwrap_or(usize::MAX)
                .saturating_add(1),
            symbol_name,
        }
    }
}

fn absolute_path(root: Option<&Path>, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.map_or_else(|| path.to_path_buf(), |root| root.join(path))
    }
}

fn documents_to_close(
    opened: &HashMap<PathBuf, (i32, String)>,
    active: &HashSet<PathBuf>,
) -> Vec<PathBuf> {
    opened
        .keys()
        .filter(|document| !active.contains(*document))
        .cloned()
        .collect()
}

fn identifier_at_cursor(text: &str, cursor: usize) -> Option<String> {
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor = cursor.saturating_sub(1);
    }
    if cursor == text.len() || !is_js_ident_byte(text.as_bytes().get(cursor).copied()) {
        cursor = cursor.checked_sub(1)?;
    }
    if !is_js_ident_byte(text.as_bytes().get(cursor).copied()) {
        return None;
    }
    let mut start = cursor;
    while start > 0 && is_js_ident_byte(text.as_bytes().get(start - 1).copied()) {
        start -= 1;
    }
    let mut end = cursor + 1;
    while is_js_ident_byte(text.as_bytes().get(end).copied()) {
        end += 1;
    }
    let first = *text.as_bytes().get(start)?;
    (first.is_ascii_alphabetic() || matches!(first, b'_' | b'$'))
        .then(|| text[start..end].to_owned())
}

const fn is_js_ident_byte(byte: Option<u8>) -> bool {
    matches!(
        byte,
        Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$')
    )
}

fn scoped_lsp_root(project_root: &Path, file_path: &Path, kind: LanguageServerKind) -> PathBuf {
    let markers: &[&str] = match kind {
        LanguageServerKind::TypeScript => &["tsconfig.json", "jsconfig.json", "package.json"],
        LanguageServerKind::Dart => &["pubspec.yaml"],
    };
    kova_core::resolve_module_root_for_markers(project_root, file_path, markers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_lsp_root_resolves_monorepo_module_roots() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root =
            std::env::temp_dir().join(format!("kova_lsp_scope_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join("storefront/src")).unwrap();
        std::fs::write(root.join("storefront/tsconfig.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("mobile/lib")).unwrap();
        std::fs::write(root.join("mobile/pubspec.yaml"), "name: mobile\n").unwrap();

        assert_eq!(
            scoped_lsp_root(
                &root,
                &root.join("storefront/src/App.tsx"),
                LanguageServerKind::TypeScript,
            ),
            root.join("storefront")
        );
        assert_eq!(
            scoped_lsp_root(
                &root,
                &root.join("mobile/lib/main.dart"),
                LanguageServerKind::Dart,
            ),
            root.join("mobile")
        );
        assert_eq!(
            scoped_lsp_root(
                &root,
                &root.join("scripts/check.ts"),
                LanguageServerKind::TypeScript,
            ),
            root
        );

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn identifier_lookup_handles_cursor_on_or_after_javascript_name() {
        assert_eq!(
            identifier_at_cursor("const value = 1", 7),
            Some("value".to_owned())
        );
        assert_eq!(
            identifier_at_cursor("const value = 1", 10),
            Some("value".to_owned())
        );
        assert_eq!(identifier_at_cursor("const value = 1", 13), None);
    }

    #[test]
    fn stale_open_documents_are_selected_for_did_close() {
        let first = PathBuf::from("/workspace/src/first.ts");
        let second = PathBuf::from("/workspace/src/second.ts");
        let opened = HashMap::from([
            (first.clone(), (1, "export const first = 1;".to_owned())),
            (second.clone(), (1, "export const second = 2;".to_owned())),
        ]);
        let active = HashSet::from([second.clone()]);

        assert_eq!(documents_to_close(&opened, &active), [first]);
    }
}
