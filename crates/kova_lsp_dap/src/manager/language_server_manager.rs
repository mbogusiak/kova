//! Single-flight hibernation and RAM accounting for standalone language servers
//! (`TypeScript` and `Dart`, `KOVA-112`).
//!
//! Mirrors [`crate::manager::JdtlsSessionManager`] (KOVA-038) for non-JVM language servers:
//! - Single-flight wake via a detached task + `tokio::sync::watch` so concurrent callers share
//!   one launch and cancelling a caller never strands others.
//! - Hibernation shuts down the server gracefully, preserves in-memory [`DiagnosticsStore`]
//!   entries, and records freed RSS bytes.
//! - Waking replays all open documents matching [`LanguageServerKind::supports_path`] with
//!   `textDocument/didOpen`, preserving unsaved buffer edits.
//! - Separate per-`(ProjectId, LanguageServerKind)` RSS sampling via [`ProcessMemoryProbe`].

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::error::LspDapError;
use crate::lsp::{
    ClientRuntimeConfig, DiagnosticsStore, LanguageServerClient, LanguageServerKind, LspEvent,
    path_to_lsp_uri,
};
use crate::manager::memory::ProcessMemoryProbe;
use crate::manager::session_manager::{
    DEFAULT_SHUTDOWN_TIMEOUT, OpenBufferProvider, ProjectId, ProjectSessionPhase,
};

/// Result of launching a standalone language server (`TypeScript` or `Dart`).
#[derive(Debug)]
pub struct LaunchedLanguageServer {
    /// Initialised JSON-RPC client.
    pub client: LanguageServerClient,
    /// OS process ID used for RSS sampling, when available.
    pub pid: Option<u32>,
}

/// Boxed future returned by [`StandaloneLspLauncher::launch`].
pub type StandaloneLaunchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<LaunchedLanguageServer, LspDapError>> + Send + 'a>>;

/// Starts a standalone language server (`TypeScript` or `Dart`) for a project.
pub trait StandaloneLspLauncher: Send + Sync {
    /// Launches and initialises `kind` for `project_root`.
    fn launch<'a>(
        &'a self,
        project_root: &'a Path,
        kind: LanguageServerKind,
    ) -> StandaloneLaunchFuture<'a>;
}

/// Production launcher starting `typescript-language-server` or the Dart analysis server.
#[derive(Debug, Clone, Copy, Default)]
pub struct CommandLspLauncher;

impl CommandLspLauncher {
    /// Creates a new [`CommandLspLauncher`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl StandaloneLspLauncher for CommandLspLauncher {
    fn launch<'a>(
        &'a self,
        project_root: &'a Path,
        kind: LanguageServerKind,
    ) -> StandaloneLaunchFuture<'a> {
        Box::pin(async move {
            let command =
                kind.command(project_root)
                    .map_err(|reason| LspDapError::SpawnFailed {
                        program: kind.label().to_owned(),
                        reason,
                    })?;
            let mut config = ClientRuntimeConfig::new(project_root);
            config.initialization_options = command.initialization_options;
            let client = LanguageServerClient::start_with_command_env(
                Path::new(&command.program),
                &command.args,
                &command.env,
                config,
            )
            .await?;
            let pid = client.child_pid();
            Ok(LaunchedLanguageServer { client, pid })
        })
    }
}

type SessionKey = (ProjectId, LanguageServerKind);
type WakeOutcome = Option<Result<Arc<LanguageServerClient>, LspDapError>>;

struct StandaloneState {
    phase: ProjectSessionPhase,
    client: Option<Arc<LanguageServerClient>>,
    pid: Option<u32>,
    last_rss_bytes: u64,
    last_freed_rss_bytes: u64,
    buffer_provider: Option<Arc<dyn OpenBufferProvider>>,
    wake: Option<watch::Receiver<WakeOutcome>>,
    diagnostics_task: Option<JoinHandle<()>>,
}

struct StandaloneEntry {
    project_root: PathBuf,
    kind: LanguageServerKind,
    launcher: Arc<dyn StandaloneLspLauncher>,
    diagnostics: Arc<DiagnosticsStore>,
    state: Mutex<StandaloneState>,
    lifecycle: tokio::sync::Mutex<()>,
}

impl StandaloneEntry {
    fn lock(&self) -> MutexGuard<'_, StandaloneState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Multi-project manager for standalone `TypeScript` and `Dart` language servers with
/// single-flight wake, hibernation, buffer replay, and isolated RSS accounting.
#[derive(Clone)]
pub struct StandaloneLspSessionManager {
    probe: Arc<dyn ProcessMemoryProbe>,
    shutdown_timeout: Duration,
    sessions: Arc<Mutex<HashMap<SessionKey, Arc<StandaloneEntry>>>>,
}

impl fmt::Debug for StandaloneLspSessionManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("StandaloneLspSessionManager")
            .field("shutdown_timeout", &self.shutdown_timeout)
            .field("sessions", &count)
            .finish_non_exhaustive()
    }
}

fn unix_now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl StandaloneLspSessionManager {
    /// Creates a new manager using `probe` for RSS sampling.
    #[must_use]
    pub fn new(probe: Arc<dyn ProcessMemoryProbe>) -> Self {
        Self {
            probe,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Overrides the graceful shutdown timeout.
    #[must_use]
    pub const fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// Registers a `(project_id, kind)` language server in [`ProjectSessionPhase::Cold`].
    pub fn register_server(
        &self,
        project_id: ProjectId,
        project_root: PathBuf,
        kind: LanguageServerKind,
        launcher: Arc<dyn StandaloneLspLauncher>,
    ) {
        let entry = Arc::new(StandaloneEntry {
            project_root,
            kind,
            launcher,
            diagnostics: Arc::new(DiagnosticsStore::new()),
            state: Mutex::new(StandaloneState {
                phase: ProjectSessionPhase::Cold,
                client: None,
                pid: None,
                last_rss_bytes: 0,
                last_freed_rss_bytes: 0,
                buffer_provider: None,
                wake: None,
                diagnostics_task: None,
            }),
            lifecycle: tokio::sync::Mutex::new(()),
        });
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((project_id, kind), entry);
    }

    /// Attaches an [`OpenBufferProvider`] used to replay open documents when the server wakes.
    ///
    /// # Errors
    /// Returns [`LspDapError::UnknownProject`] when `(project_id, kind)` is not registered.
    pub fn set_buffer_provider(
        &self,
        project_id: &ProjectId,
        kind: LanguageServerKind,
        provider: Arc<dyn OpenBufferProvider>,
    ) -> Result<(), LspDapError> {
        let entry = self.entry(project_id, kind)?;
        entry.lock().buffer_provider = Some(provider);
        Ok(())
    }

    /// Returns the current [`ProjectSessionPhase`] for `(project_id, kind)`.
    ///
    /// # Errors
    /// Returns [`LspDapError::UnknownProject`] when `(project_id, kind)` is not registered.
    pub fn phase(
        &self,
        project_id: &ProjectId,
        kind: LanguageServerKind,
    ) -> Result<ProjectSessionPhase, LspDapError> {
        Ok(self.entry(project_id, kind)?.lock().phase.clone())
    }

    /// Returns the preserved [`DiagnosticsStore`] for `(project_id, kind)`.
    ///
    /// # Errors
    /// Returns [`LspDapError::UnknownProject`] when `(project_id, kind)` is not registered.
    pub fn diagnostics(
        &self,
        project_id: &ProjectId,
        kind: LanguageServerKind,
    ) -> Result<Arc<DiagnosticsStore>, LspDapError> {
        Ok(Arc::clone(&self.entry(project_id, kind)?.diagnostics))
    }

    /// Returns the last sampled RSS in bytes for `(project_id, kind)` (`0` if not registered or sleeping).
    #[must_use]
    pub fn last_rss_bytes(&self, project_id: &ProjectId, kind: LanguageServerKind) -> u64 {
        self.entry(project_id, kind)
            .map_or(0, |e| e.lock().last_rss_bytes)
    }

    /// Returns the RSS bytes freed on the most recent hibernation of `(project_id, kind)`.
    #[must_use]
    pub fn last_freed_rss_bytes(&self, project_id: &ProjectId, kind: LanguageServerKind) -> u64 {
        self.entry(project_id, kind)
            .map_or(0, |e| e.lock().last_freed_rss_bytes)
    }

    /// Samples live RSS for `(project_id, kind)` if it has an active PID.
    pub async fn sample_rss_bytes(
        &self,
        project_id: &ProjectId,
        kind: LanguageServerKind,
    ) -> Option<u64> {
        let Ok(entry) = self.entry(project_id, kind) else {
            return None;
        };
        let pid = entry.lock().pid?;
        let sampled = self.probe.sample_pid_rss(pid).await.ok().flatten();
        let mut state = entry.lock();
        if let Some(bytes) = sampled {
            state.last_rss_bytes = bytes;
            if let ProjectSessionPhase::Ready {
                ref mut last_rss_bytes,
                ..
            } = state.phase
            {
                *last_rss_bytes = Some(bytes);
            }
        }
        sampled
    }

    /// Single-flight start/wake for `(project_id, kind)`, replaying open documents on wake.
    ///
    /// # Errors
    /// Returns [`LspDapError`] if the server is unregistered, fails to launch, or document replay fails.
    pub async fn ensure_ready(
        &self,
        project_id: &ProjectId,
        kind: LanguageServerKind,
    ) -> Result<Arc<LanguageServerClient>, LspDapError> {
        let entry = self.entry(project_id, kind)?;
        let mut rx = {
            let mut state = entry.lock();
            if let Some(client) = &state.client
                && state.phase.is_ready()
            {
                return Ok(Arc::clone(client));
            }
            if let Some(existing) = &state.wake {
                existing.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                state.wake = Some(rx.clone());
                let next_phase = if state.phase.is_hibernated() {
                    ProjectSessionPhase::Waking
                } else {
                    ProjectSessionPhase::Starting
                };
                state.phase = next_phase;
                let entry_clone = Arc::clone(&entry);
                let probe = Arc::clone(&self.probe);
                tokio::spawn(async move {
                    let result = launch_and_replay(&entry_clone, &probe).await;
                    {
                        let mut st = entry_clone.lock();
                        st.wake = None;
                        if let Err(err) = &result {
                            st.phase = ProjectSessionPhase::Failed(err.to_string());
                        }
                    }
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
                return Err(LspDapError::TransportClosed);
            }
        }
    }

    /// Hibernates `(project_id, kind)`, preserving diagnostics and shutting down the server.
    ///
    /// # Errors
    /// Returns [`LspDapError::UnknownProject`] when `(project_id, kind)` is not registered.
    pub async fn hibernate_server(
        &self,
        project_id: &ProjectId,
        kind: LanguageServerKind,
    ) -> Result<u64, LspDapError> {
        let entry = self.entry(project_id, kind)?;
        let _guard = entry.lifecycle.lock().await;

        let (client, pid, prior_rss, diag_task) = {
            let mut state = entry.lock();
            if state.phase.is_hibernated() || matches!(state.phase, ProjectSessionPhase::Cold) {
                return Ok(0);
            }
            state.phase = ProjectSessionPhase::Hibernating;
            (
                state.client.take(),
                state.pid.take(),
                state.last_rss_bytes,
                state.diagnostics_task.take(),
            )
        };

        if let Some(task) = diag_task {
            task.abort();
        }

        let sampled_rss = match pid {
            Some(p) => self
                .probe
                .sample_pid_rss(p)
                .await
                .ok()
                .flatten()
                .or((prior_rss > 0).then_some(prior_rss)),
            None => (prior_rss > 0).then_some(prior_rss),
        };

        if let Some(client) = client {
            drop(client.shutdown_graceful(self.shutdown_timeout).await);
        }

        let freed = sampled_rss.unwrap_or(0);
        let diagnostics_count = entry.diagnostics.total_count();
        let mut state = entry.lock();
        state.last_rss_bytes = 0;
        state.last_freed_rss_bytes = freed;
        state.phase = ProjectSessionPhase::Hibernated {
            diagnostics_count,
            hibernated_at_unix_s: unix_now_s(),
            last_rss_bytes_freed: sampled_rss,
        };
        Ok(freed)
    }

    /// Hibernates all registered standalone servers (`TypeScript` and `Dart`) for `project_id`,
    /// returning total RSS bytes freed.
    pub async fn hibernate_project(&self, project_id: &ProjectId) -> u64 {
        let kinds: Vec<LanguageServerKind> = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .filter(|(pid, _)| pid == project_id)
            .map(|(_, kind)| *kind)
            .collect();
        let mut total_freed = 0u64;
        for kind in kinds {
            if let Ok(freed) = self.hibernate_server(project_id, kind).await {
                total_freed = total_freed.saturating_add(freed);
            }
        }
        total_freed
    }

    /// Lists all registered `LanguageServerKind`s for `project_id`.
    #[must_use]
    pub fn registered_kinds(&self, project_id: &ProjectId) -> Vec<LanguageServerKind> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .filter(|(pid, _)| pid == project_id)
            .map(|(_, kind)| *kind)
            .collect()
    }

    fn entry(
        &self,
        project_id: &ProjectId,
        kind: LanguageServerKind,
    ) -> Result<Arc<StandaloneEntry>, LspDapError> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(project_id.clone(), kind))
            .cloned()
            .ok_or_else(|| LspDapError::UnknownProject {
                project_id: format!("{project_id}:{}", kind.label()),
            })
    }
}

async fn launch_and_replay(
    entry: &Arc<StandaloneEntry>,
    probe: &Arc<dyn ProcessMemoryProbe>,
) -> Result<Arc<LanguageServerClient>, LspDapError> {
    let _guard = entry.lifecycle.lock().await;
    if let Some(client) = entry.lock().client.clone() {
        return Ok(client);
    }

    let launched = entry
        .launcher
        .launch(&entry.project_root, entry.kind)
        .await?;
    let client = Arc::new(launched.client);
    let pid = launched.pid;

    // Forward diagnostics into the preserved DiagnosticsStore.
    let mut events_rx = client.subscribe_events();
    let store = Arc::clone(&entry.diagnostics);
    let diag_task = tokio::spawn(async move {
        loop {
            match events_rx.recv().await {
                Ok(LspEvent::DiagnosticsReceived {
                    uri,
                    version,
                    diagnostics_json,
                }) => {
                    let diagnostics = if diagnostics_json.is_null() {
                        json!([])
                    } else {
                        diagnostics_json
                    };
                    if let Ok(params) =
                        serde_json::from_value::<lsp_types::PublishDiagnosticsParams>(json!({
                            "uri": uri,
                            "version": version,
                            "diagnostics": diagnostics,
                        }))
                    {
                        let _ = store.apply_publish_diagnostics(params);
                    }
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // Replay all open documents matching this language server kind.
    let provider = entry.lock().buffer_provider.clone();
    if let Some(provider) = provider {
        for buffer in provider.open_buffers() {
            if !entry.kind.supports_path(&buffer.path) {
                continue;
            }
            let uri = path_to_lsp_uri(&buffer.path)?;
            let language_id = if buffer.language_id.is_empty() {
                entry.kind.language_id(&buffer.path).to_owned()
            } else {
                buffer.language_id
            };
            client
                .notify(
                    "textDocument/didOpen",
                    json!({
                        "textDocument": {
                            "uri": uri.as_str(),
                            "languageId": language_id,
                            "version": buffer.snapshot.version().as_u64(),
                            "text": buffer.snapshot.text(),
                        }
                    }),
                )
                .await?;
        }
    }

    let sampled_rss = match pid {
        Some(p) => probe.sample_pid_rss(p).await.ok().flatten(),
        None => None,
    };

    let mut state = entry.lock();
    state.client = Some(Arc::clone(&client));
    state.pid = pid;
    state.last_rss_bytes = sampled_rss.unwrap_or(0);
    state.diagnostics_task = Some(diag_task);
    state.phase = ProjectSessionPhase::Ready {
        pid,
        last_rss_bytes: sampled_rss,
    };
    Ok(client)
}
