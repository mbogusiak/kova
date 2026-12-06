//! Stateless Herdr Core JSON-RPC adapter implementing only confirmed contract methods.
//!
//! Guarantees:
//! - Fail-closed handshake (`hello` + `rpc.discover`) checking generation and required methods.
//! - Zero automatic retry for mutating calls (`run`, `send`, `keys`, `interrupt`, `kill`).
//! - Complete ADR KOVA-101 error mapping from Core error codes to Kova boundary errors.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::model::{BlockedKind, CoreAvailability, CoreCapabilities, CoreIdentity, HerdrError};
use super::protocol::{
    CoreErrorCode, DiscoverResult, EventsSubscribeParams, EventsSubscribeResult, HelloParams,
    HelloResult, JSONRPC_VERSION, JsonRpcErrorObject, JsonRpcRequest, METHOD_EVENTS_SUBSCRIBE,
    METHOD_HELLO, METHOD_RPC_DISCOVER, METHOD_TERMINAL_GET, METHOD_TERMINAL_INTERRUPT,
    METHOD_TERMINAL_KEYS, METHOD_TERMINAL_KILL, METHOD_TERMINAL_LIST, METHOD_TERMINAL_READ,
    METHOD_TERMINAL_RUN, METHOD_TERMINAL_SEND, METHOD_TERMINAL_WAIT, REQUIRED_CORE_METHODS,
    SUPPORTED_PROTOCOL_GENERATION, TerminalGetParams, TerminalGetResult, TerminalInterruptParams,
    TerminalInterruptResult, TerminalKeysParams, TerminalKeysResult, TerminalKillParams,
    TerminalKillResult, TerminalListParams, TerminalListResult, TerminalReadParams,
    TerminalReadResult, TerminalRunParams, TerminalRunResult, TerminalSendParams,
    TerminalSendResult, TerminalWaitParams, TerminalWaitResult, is_unsupported_contract_method,
};
use super::transport::HerdrTransport;

/// Stateless JSON-RPC 2.0 client for the confirmed Herdr Core 0.1.23 contract.
#[derive(Debug)]
pub struct HerdrAdapter<T: HerdrTransport> {
    transport: Arc<T>,
    next_id: AtomicU64,
    expected_generation: u32,
}

impl<T: HerdrTransport> HerdrAdapter<T> {
    /// Creates a new adapter targeting [`SUPPORTED_PROTOCOL_GENERATION`].
    #[must_use]
    pub fn new(transport: Arc<T>) -> Self {
        Self::with_expected_generation(transport, SUPPORTED_PROTOCOL_GENERATION)
    }

    /// Creates a new adapter expecting a specific Core protocol generation.
    #[must_use]
    pub fn with_expected_generation(transport: Arc<T>, expected_generation: u32) -> Self {
        Self {
            transport,
            next_id: AtomicU64::new(1),
            expected_generation,
        }
    }

    /// Returns the underlying transport handle.
    #[must_use]
    pub fn transport(&self) -> &Arc<T> {
        &self.transport
    }

    /// Rejects any unsupported or undocumented RPC method (e.g. `terminal.split`, `agent.*`,
    /// `terminal.keep`) without sending a wire request.
    ///
    /// # Errors
    /// Always returns [`HerdrError::UnsupportedOperation`].
    pub fn reject_unsupported_method(&self, method: &str) -> Result<(), HerdrError> {
        let reason = if is_unsupported_contract_method(method) {
            "method is outside the confirmed Herdr Core 0.1.23 contract (ADR KOVA-101)"
        } else {
            "method is disabled by Kova adapter policy"
        };
        Err(HerdrError::UnsupportedOperation {
            method: method.to_owned(),
            reason: reason.to_owned(),
        })
    }

    /// Executes `hello` and `rpc.discover`, failing closed on generation mismatch, missing
    /// required methods, malformed responses, or transport loss.
    pub async fn handshake(&self) -> CoreAvailability {
        let hello_params = HelloParams {
            client: "kova".to_owned(),
            generation: self.expected_generation,
        };
        let hello: HelloResult = match self.call_typed(METHOD_HELLO, &hello_params, None).await {
            Ok(result) => result,
            Err(HerdrError::IncompatibleCore {
                observed_version,
                observed_generation,
                reason,
            }) => {
                return CoreAvailability::Incompatible {
                    observed_version,
                    observed_generation,
                    reason,
                };
            }
            Err(error) => {
                return CoreAvailability::Unavailable {
                    reason: error.to_string(),
                    stale_snapshot: false,
                };
            }
        };

        if hello.generation != self.expected_generation {
            return CoreAvailability::Incompatible {
                observed_version: Some(hello.version),
                observed_generation: Some(hello.generation),
                reason: format!(
                    "expected protocol generation {}, observed {}",
                    self.expected_generation, hello.generation
                ),
            };
        }

        let discover_value = match self
            .call_raw(METHOD_RPC_DISCOVER, serde_json::json!({}), None)
            .await
        {
            Ok(value) => value,
            Err(HerdrError::CoreUnavailable { reason }) => {
                return CoreAvailability::Unavailable {
                    reason,
                    stale_snapshot: false,
                };
            }
            Err(error) => {
                return CoreAvailability::Incompatible {
                    observed_version: Some(hello.version),
                    observed_generation: Some(hello.generation),
                    reason: format!("capability discovery failed: {error}"),
                };
            }
        };

        let discovered = match DiscoverResult::from_json_value(&discover_value) {
            Ok(result) => result,
            Err(reason) => {
                return CoreAvailability::Incompatible {
                    observed_version: Some(hello.version),
                    observed_generation: Some(hello.generation),
                    reason,
                };
            }
        };

        let missing: Vec<&str> = REQUIRED_CORE_METHODS
            .iter()
            .copied()
            .filter(|method| !discovered.methods.contains(*method))
            .collect();
        if !missing.is_empty() {
            return CoreAvailability::Incompatible {
                observed_version: Some(hello.version),
                observed_generation: Some(hello.generation),
                reason: format!("missing required Core methods: {}", missing.join(", ")),
            };
        }

        let supports_split = discovered.methods.contains("terminal.split");
        let supports_agent_api = discovered
            .methods
            .iter()
            .any(|method| method.starts_with("agent."));
        let capabilities = CoreCapabilities {
            methods: discovered.methods,
            supports_split,
            supports_agent_api,
            // Kept disabled until agent-specific OSC 7577 resume is verified (ADR KOVA-101).
            supports_resume: false,
        };

        CoreAvailability::Ready {
            version: hello.version,
            generation: hello.generation,
            core: CoreIdentity {
                machine: hello.machine,
                core_id: hello.core_id,
                generation: hello.generation,
            },
            capabilities,
        }
    }

    /// Calls `terminal.list`.
    ///
    /// # Errors
    /// Returns [`HerdrError`] on transport loss, malformed payload, or Core error.
    pub async fn list(
        &self,
        params: &TerminalListParams,
    ) -> Result<TerminalListResult, HerdrError> {
        self.call_typed(METHOD_TERMINAL_LIST, params, None).await
    }

    /// Calls `terminal.run` once (never auto-retries).
    ///
    /// # Errors
    /// Returns mapped [`HerdrError`] for `invalid_params`, `name_taken`, `spawn_failed`,
    /// `unavailable`, `invalid_template`, `not_found`, `machine_unknown`, `config`, or transport
    /// failure.
    pub async fn start(&self, params: &TerminalRunParams) -> Result<TerminalRunResult, HerdrError> {
        let context = params.name.as_deref().or(params.template.as_deref());
        self.call_typed(METHOD_TERMINAL_RUN, params, context).await
    }

    /// Calls `terminal.get`.
    ///
    /// # Errors
    /// Returns [`HerdrError::TerminalMissing`], [`HerdrError::MachineUnavailable`], or transport
    /// error.
    pub async fn get(&self, target: &str) -> Result<TerminalGetResult, HerdrError> {
        let params = TerminalGetParams {
            target: target.to_owned(),
        };
        self.call_typed(METHOD_TERMINAL_GET, &params, Some(target))
            .await
    }

    /// Calls `terminal.read`.
    ///
    /// # Errors
    /// Returns [`HerdrError::TerminalMissing`], [`HerdrError::MachineUnavailable`], or transport
    /// error.
    pub async fn read(
        &self,
        params: &TerminalReadParams,
    ) -> Result<TerminalReadResult, HerdrError> {
        self.call_typed(METHOD_TERMINAL_READ, params, Some(params.target.as_str()))
            .await
    }

    /// Calls `terminal.send` once (never sets `force`, never auto-retries).
    ///
    /// # Errors
    /// Returns mapped [`HerdrError`] for `blocked`, `status_mismatch`, `cancelled`, `finished`,
    /// `not_found`, `machine_unknown`, `unavailable`, `invalid_params`, `config`, or transport
    /// failure.
    pub async fn send(
        &self,
        params: &TerminalSendParams,
    ) -> Result<TerminalSendResult, HerdrError> {
        self.call_typed(METHOD_TERMINAL_SEND, params, Some(params.target.as_str()))
            .await
    }

    /// Calls `terminal.keys` once (never auto-retries).
    ///
    /// # Errors
    /// Returns mapped [`HerdrError`] on Core or transport failure.
    pub async fn keys(
        &self,
        params: &TerminalKeysParams,
    ) -> Result<TerminalKeysResult, HerdrError> {
        self.call_typed(METHOD_TERMINAL_KEYS, params, Some(params.target.as_str()))
            .await
    }

    /// Calls `terminal.wait`.
    ///
    /// # Errors
    /// Returns mapped [`HerdrError`] on Core or transport failure.
    pub async fn wait(
        &self,
        params: &TerminalWaitParams,
    ) -> Result<TerminalWaitResult, HerdrError> {
        self.call_typed(METHOD_TERMINAL_WAIT, params, Some(params.target.as_str()))
            .await
    }

    /// Calls `terminal.interrupt` once (never escalates to kill, never auto-retries).
    ///
    /// # Errors
    /// Returns mapped [`HerdrError`] on Core or transport failure.
    pub async fn interrupt(
        &self,
        params: &TerminalInterruptParams,
    ) -> Result<TerminalInterruptResult, HerdrError> {
        self.call_typed(
            METHOD_TERMINAL_INTERRUPT,
            params,
            Some(params.target.as_str()),
        )
        .await
    }

    /// Calls `terminal.kill` once (callers must validate explicit [`super::model::KillConfirmation`]
    /// and ownership first; never auto-retries).
    ///
    /// # Errors
    /// Returns mapped [`HerdrError`] on Core or transport failure.
    pub async fn kill(
        &self,
        params: &TerminalKillParams,
    ) -> Result<TerminalKillResult, HerdrError> {
        self.call_typed(METHOD_TERMINAL_KILL, params, Some(params.target.as_str()))
            .await
    }

    /// Calls `events.subscribe`.
    ///
    /// # Errors
    /// Returns mapped [`HerdrError`] on Core or transport failure.
    pub async fn subscribe_events(
        &self,
        params: &EventsSubscribeParams,
    ) -> Result<EventsSubscribeResult, HerdrError> {
        self.call_typed(METHOD_EVENTS_SUBSCRIBE, params, params.target.as_deref())
            .await
    }

    async fn call_typed<P, R>(
        &self,
        method: &str,
        params: &P,
        target_hint: Option<&str>,
    ) -> Result<R, HerdrError>
    where
        P: Serialize + Sync,
        R: DeserializeOwned,
    {
        let params_val =
            serde_json::to_value(params).map_err(|error| HerdrError::InvalidRequest {
                reason: format!("failed to serialize params for `{method}`: {error}"),
            })?;
        let raw = self.call_raw(method, params_val, target_hint).await?;
        serde_json::from_value(raw).map_err(|error| HerdrError::MalformedResponse {
            reason: format!("failed to decode `{method}` result: {error}"),
        })
    }

    async fn call_raw(
        &self,
        method: &str,
        params: Value,
        target_hint: Option<&str>,
    ) -> Result<Value, HerdrError> {
        if is_unsupported_contract_method(method) {
            return Err(HerdrError::UnsupportedOperation {
                method: method.to_owned(),
                reason: "method is outside the confirmed Herdr Core 0.1.23 contract".to_owned(),
            });
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = JsonRpcRequest::new(id, method, params);
        let response = self.transport.call(request).await?;
        if response.jsonrpc != JSONRPC_VERSION {
            return Err(HerdrError::MalformedResponse {
                reason: format!("unexpected jsonrpc version `{}`", response.jsonrpc),
            });
        }
        if let Some(resp_id) = response.id
            && resp_id != id
        {
            return Err(HerdrError::MalformedResponse {
                reason: format!("response id {resp_id} did not match request id {id}"),
            });
        }
        if let Some(error) = response.error {
            return Err(map_rpc_error(method, &error, target_hint));
        }
        response
            .result
            .ok_or_else(|| HerdrError::MalformedResponse {
                reason: format!(
                    "JSON-RPC response for `{method}` contained neither result nor error"
                ),
            })
    }
}

fn map_rpc_error(
    method: &str,
    error: &JsonRpcErrorObject,
    target_hint: Option<&str>,
) -> HerdrError {
    let code = CoreErrorCode::from_rpc_error(error);
    let hint = target_hint.unwrap_or("<unknown>").to_owned();
    match code {
        CoreErrorCode::UnsupportedGeneration => {
            let observed_version = error
                .data
                .as_ref()
                .and_then(|d| d.get("version").and_then(Value::as_str))
                .map(str::to_owned);
            let observed_generation = error
                .data
                .as_ref()
                .and_then(|d| d.get("generation").and_then(Value::as_u64))
                .and_then(|g| u32::try_from(g).ok());
            HerdrError::IncompatibleCore {
                observed_version,
                observed_generation,
                reason: error.message.clone(),
            }
        }
        CoreErrorCode::InvalidParams | CoreErrorCode::Config => HerdrError::InvalidRequest {
            reason: format!("{method}: {}", error.message),
        },
        CoreErrorCode::NameTaken => HerdrError::NameConflict { name: hint },
        CoreErrorCode::SpawnFailed => HerdrError::StartFailed {
            reason: error.message.clone(),
        },
        CoreErrorCode::Unavailable => HerdrError::CoreUnavailable {
            reason: error.message.clone(),
        },
        CoreErrorCode::InvalidTemplate => HerdrError::UnsupportedTemplate { template: hint },
        CoreErrorCode::NotFound => HerdrError::TerminalMissing { address: hint },
        CoreErrorCode::MachineUnknown => HerdrError::MachineUnavailable { machine: hint },
        CoreErrorCode::Finished => HerdrError::TerminalFinished { address: hint },
        CoreErrorCode::Blocked => {
            let kind = error
                .data
                .as_ref()
                .and_then(|d| d.get("kind").and_then(Value::as_str))
                .map(BlockedKind::from_osc_kind);
            let summary = error
                .data
                .as_ref()
                .and_then(|d| d.get("summary").and_then(Value::as_str))
                .map(str::to_owned);
            HerdrError::BlockedForHuman { kind, summary }
        }
        CoreErrorCode::StatusMismatch => HerdrError::StatusMismatch {
            reason: error.message.clone(),
        },
        CoreErrorCode::Cancelled => HerdrError::Cancelled {
            reason: error.message.clone(),
        },
        CoreErrorCode::NeedsTarget => HerdrError::NeedsTarget {
            reason: error.message.clone(),
        },
        CoreErrorCode::NeedsFramed => HerdrError::NeedsFramed {
            reason: error.message.clone(),
        },
        CoreErrorCode::Unknown(raw) => HerdrError::ProtocolError {
            code: raw,
            message: error.message.clone(),
        },
    }
}
