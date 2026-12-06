//! Asynchronous JSON-RPC transport abstraction for Herdr Core.
//!
//! No silent fallback to Kova's local `PtySession` or shell is ever performed when Herdr Core is
//! missing or unreachable.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use kova_config::ChildProcessEnvironment;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use super::model::HerdrError;
use super::protocol::{JsonRpcRequest, JsonRpcResponse};

/// Default per-RPC call timeout for [`LocalCliTransport`].
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Boxed `Send` future returned by [`HerdrTransport::call`].
pub type TransportFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Transport abstraction for sending JSON-RPC 2.0 requests to Herdr Core.
pub trait HerdrTransport: Send + Sync + fmt::Debug {
    /// Sends a single JSON-RPC 2.0 request and awaits the raw JSON-RPC response.
    ///
    /// Implementations must NOT automatically retry mutating requests.
    fn call(
        &self,
        request: JsonRpcRequest,
    ) -> TransportFuture<'_, Result<JsonRpcResponse, HerdrError>>;
}

/// Configuration for [`LocalCliTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCliTransportConfig {
    /// Path or executable name of the Herdr CLI binary (default `"hc"`).
    pub binary: PathBuf,
    /// Optional isolated session name (`HC_SESSION`) for dedicated test or user sessions.
    pub session: Option<String>,
    /// Optional isolated XDG state directory override (`XDG_STATE_HOME`).
    pub xdg_state_home: Option<PathBuf>,
    /// Maximum time to wait for a single RPC round-trip.
    pub timeout: Duration,
}

impl Default for LocalCliTransportConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("hc"),
            session: None,
            xdg_state_home: None,
            timeout: DEFAULT_RPC_TIMEOUT,
        }
    }
}

/// Production transport communicating with a local Herdr Core over its documented CLI JSON-RPC
/// bridge without ever falling back to `PtySession`.
#[derive(Debug, Clone)]
pub struct LocalCliTransport {
    config: LocalCliTransportConfig,
}

impl LocalCliTransport {
    /// Creates a new local transport with the given configuration.
    #[must_use]
    pub const fn new(config: LocalCliTransportConfig) -> Self {
        Self { config }
    }

    /// Returns the transport configuration.
    #[must_use]
    pub const fn config(&self) -> &LocalCliTransportConfig {
        &self.config
    }
}

impl HerdrTransport for LocalCliTransport {
    fn call(
        &self,
        request: JsonRpcRequest,
    ) -> TransportFuture<'_, Result<JsonRpcResponse, HerdrError>> {
        Box::pin(async move {
            let payload =
                serde_json::to_vec(&request).map_err(|error| HerdrError::InvalidRequest {
                    reason: format!("failed to serialize JSON-RPC request: {error}"),
                })?;

            let mut overrides = BTreeMap::new();
            if let Some(session) = &self.config.session {
                overrides.insert("HC_SESSION".to_owned(), session.clone());
            }
            if let Some(state_dir) = &self.config.xdg_state_home {
                overrides.insert(
                    "XDG_STATE_HOME".to_owned(),
                    state_dir.to_string_lossy().into_owned(),
                );
            }
            let child_env = ChildProcessEnvironment::from_process(&overrides).map_err(|error| {
                HerdrError::EnvIsolationFailed {
                    reason: error.to_string(),
                }
            })?;

            let mut cmd = Command::new(&self.config.binary);
            cmd.arg("rpc")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .env_clear()
                .envs(child_env.variables());

            let mut child = cmd.spawn().map_err(|error| HerdrError::CoreUnavailable {
                reason: format!(
                    "failed to spawn Herdr CLI `{}`: {error}",
                    self.config.binary.display()
                ),
            })?;

            if let Some(mut stdin) = child.stdin.take() {
                if let Err(error) = stdin.write_all(&payload).await {
                    return Err(HerdrError::CoreUnavailable {
                        reason: format!("failed to write JSON-RPC request to Herdr CLI: {error}"),
                    });
                }
                drop(stdin.write_all(b"\n").await);
                drop(stdin.shutdown().await);
            }

            let output = tokio::time::timeout(self.config.timeout, child.wait_with_output())
                .await
                .map_err(|_| HerdrError::CoreUnavailable {
                    reason: format!(
                        "Herdr RPC `{}` timed out after {} ms",
                        request.method,
                        self.config.timeout.as_millis()
                    ),
                })?
                .map_err(|error| HerdrError::CoreUnavailable {
                    reason: format!("Herdr CLI transport I/O failed: {error}"),
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                return Err(HerdrError::CoreUnavailable {
                    reason: if stderr.is_empty() {
                        format!("Herdr CLI exited with status {}", output.status)
                    } else {
                        format!("Herdr CLI exited with status {}: {stderr}", output.status)
                    },
                });
            }

            serde_json::from_slice::<JsonRpcResponse>(&output.stdout).map_err(|error| {
                HerdrError::MalformedResponse {
                    reason: format!("invalid JSON-RPC response from Herdr Core: {error}"),
                }
            })
        })
    }
}

/// Deterministic transport that always reports Herdr Core as unavailable.
#[derive(Debug, Clone)]
pub struct UnavailableTransport {
    reason: String,
}

impl UnavailableTransport {
    /// Creates an unavailable transport reporting `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl HerdrTransport for UnavailableTransport {
    fn call(
        &self,
        _request: JsonRpcRequest,
    ) -> TransportFuture<'_, Result<JsonRpcResponse, HerdrError>> {
        let reason = self.reason.clone();
        Box::pin(async move { Err(HerdrError::CoreUnavailable { reason }) })
    }
}
