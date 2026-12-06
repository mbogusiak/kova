//! Per-worktree port registry distinguishing configured offsets/ports from actual listening
//! endpoints (`KOVA-105`).
//!
//! Every Run process and port reservation is bound to a [`WorktreeId`]:
//! - Offset and port collisions across worktrees are detected **before** spawning a process and
//!   never overwrite another worktree's running service.
//! - Port offsets are passed through **explicit** configuration ([`PortOffsetConfig`]) rather than
//!   implicitly rewriting framework configuration files.
//! - Active listening endpoints are tracked separately from configured ports so the UI badge can
//!   show both and enable the open-in-browser action **only** when a listener is confirmed.
//! - Reservations are released deterministically on process stop, normal exit, or crash.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::WorktreeId;

/// Default explicit environment variable carrying a worktree's configured port offset.
pub const DEFAULT_PORT_OFFSET_ENV_VAR: &str = "KOVA_PORT_OFFSET";

/// Explicit port offset configuration passed to a worktree Run process.
///
/// The system never assumes a framework's configuration files can be rewritten automatically;
/// callers opt in to passing the offset or resolved port via explicit environment variables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortOffsetConfig {
    /// Optional base TCP port declared by the project or run configuration (for example `8080`).
    pub base_port: Option<u16>,
    /// Explicit port offset applied on top of `base_port` (typically [`WorktreeId::port_offset`]).
    pub port_offset: u16,
    /// Optional explicit environment variable name receiving `port_offset` (e.g. `KOVA_PORT_OFFSET`).
    pub offset_env_var: Option<String>,
    /// Optional explicit environment variable name receiving `configured_port()` (e.g. `PORT`).
    pub port_env_var: Option<String>,
}

impl PortOffsetConfig {
    /// Creates an explicit configuration using `worktree_id.port_offset()` and
    /// [`DEFAULT_PORT_OFFSET_ENV_VAR`].
    ///
    /// Does not set `port_env_var` unless the caller opts in via [`Self::with_port_env_var`].
    #[must_use]
    pub fn for_worktree(worktree_id: &WorktreeId, base_port: Option<u16>) -> Self {
        Self {
            base_port,
            port_offset: worktree_id.port_offset(),
            offset_env_var: Some(DEFAULT_PORT_OFFSET_ENV_VAR.to_owned()),
            port_env_var: None,
        }
    }

    /// Creates an explicit configuration with a caller-provided base port and offset.
    #[must_use]
    pub const fn explicit(base_port: Option<u16>, port_offset: u16) -> Self {
        Self {
            base_port,
            port_offset,
            offset_env_var: None,
            port_env_var: None,
        }
    }

    /// Sets the explicit environment variable name that receives `port_offset`.
    #[must_use]
    pub fn with_offset_env_var(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.offset_env_var = (!name.trim().is_empty()).then_some(name);
        self
    }

    /// Sets the explicit environment variable name that receives `configured_port()`.
    #[must_use]
    pub fn with_port_env_var(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.port_env_var = (!name.trim().is_empty()).then_some(name);
        self
    }

    /// Resolves `base_port + port_offset` if `base_port` is configured.
    ///
    /// # Errors
    /// Returns [`PortConflictError::InvalidPort`] if `base_port` is `Some(0)`, or
    /// [`PortConflictError::PortOverflow`] if `base_port + port_offset` exceeds `u16::MAX`.
    pub fn configured_port(&self) -> Result<Option<u16>, PortConflictError> {
        let Some(base) = self.base_port else {
            return Ok(None);
        };
        if base == 0 {
            return Err(PortConflictError::InvalidPort { port: 0 });
        }
        let port = base
            .checked_add(self.port_offset)
            .ok_or(PortConflictError::PortOverflow {
                base_port: base,
                offset: self.port_offset,
            })?;
        Ok(Some(port))
    }

    /// Produces the explicit environment variables declared by this configuration.
    ///
    /// Only emits variables explicitly named in [`Self::offset_env_var`] / [`Self::port_env_var`];
    /// never synthesizes framework-specific flags or config rewrites.
    ///
    /// # Errors
    /// Returns an error if [`Self::configured_port`] fails validation.
    pub fn explicit_env_vars(&self) -> Result<BTreeMap<String, String>, PortConflictError> {
        let mut vars = BTreeMap::new();
        if let Some(name) = self.offset_env_var.as_deref().map(str::trim)
            && !name.is_empty()
        {
            vars.insert(name.to_owned(), self.port_offset.to_string());
        }
        if let Some(name) = self.port_env_var.as_deref().map(str::trim)
            && !name.is_empty()
            && let Some(port) = self.configured_port()?
        {
            vars.insert(name.to_owned(), port.to_string());
        }
        Ok(vars)
    }
}

/// A confirmed listening network endpoint reported by output parsing or TCP probing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ListeningEndpoint {
    /// URL scheme (`"http"` or `"https"`).
    pub scheme: String,
    /// Bind host reported by the process (e.g. `"127.0.0.1"`, `"localhost"`, `"0.0.0.0"`).
    pub host: String,
    /// Actual TCP port the process is listening on.
    pub port: u16,
    /// Optional URL path (e.g. `""` or `"/api"`).
    pub path: String,
}

impl ListeningEndpoint {
    /// Creates a new listening endpoint.
    #[must_use]
    pub fn new(
        scheme: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        path: impl Into<String>,
    ) -> Self {
        Self {
            scheme: scheme.into(),
            host: host.into(),
            port,
            path: path.into(),
        }
    }

    /// Convenience constructor for `http://127.0.0.1:<port>`.
    #[must_use]
    pub fn http_localhost(port: u16) -> Self {
        Self::new("http", "127.0.0.1", port, "")
    }

    /// Returns a browser-openable URL, normalizing wildcard bind addresses (`0.0.0.0`, `::`,
    /// `[::]`, `*`) to `127.0.0.1`.
    #[must_use]
    pub fn open_url(&self) -> String {
        let scheme = if self.scheme.is_empty() {
            "http"
        } else {
            self.scheme.as_str()
        };
        let host = match self.host.trim() {
            "" | "0.0.0.0" | "::" | "[::]" | "*" => "127.0.0.1",
            "::1" => "[::1]",
            other => other,
        };
        format!("{scheme}://{host}:{}{}", self.port, self.path)
    }
}

/// Lifecycle state of a worktree Run process's port reservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PortLifecycleState {
    /// Port/offset is reserved before process start; no listener is confirmed yet.
    Reserved,
    /// Process listener has been confirmed by output parsing or TCP probing.
    Listening {
        /// Confirmed listening endpoint.
        endpoint: ListeningEndpoint,
    },
    /// Process has stopped, exited, or crashed and its reservation has been released.
    Exited {
        /// Exit code (`None` when stopped by signal or failed to start).
        exit_code: Option<i32>,
    },
}

/// Request to reserve a port/offset for a Run process inside a specific worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortReservationRequest {
    /// Worktree owning the Run process.
    pub worktree_id: WorktreeId,
    /// Monotonic run identifier within the shell/host.
    pub run_id: u64,
    /// Human-readable label for the service/run (e.g. `"Spring Boot"`).
    pub service_label: String,
    /// Explicit offset and optional base port configuration.
    pub config: PortOffsetConfig,
}

/// Active port reservation tracked by [`WorktreePortRegistry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortReservation {
    /// Worktree owning this reservation.
    pub worktree_id: WorktreeId,
    /// Monotonic run identifier owning this reservation.
    pub run_id: u64,
    /// OS process identifier once spawned (`None` before spawn).
    pub process_id: Option<u32>,
    /// Human-readable service label.
    pub service_label: String,
    /// Explicit configured offset.
    pub configured_offset: u16,
    /// Optional configured TCP port (`base_port + configured_offset`).
    pub configured_port: Option<u16>,
    /// Actual confirmed listening endpoint, if any (may differ from `configured_port`).
    pub listening: Option<ListeningEndpoint>,
    /// Current lifecycle state.
    pub state: PortLifecycleState,
}

impl PortReservation {
    /// Returns the confirmed active listening port, or `None` if not yet listening.
    #[must_use]
    pub const fn active_port(&self) -> Option<u16> {
        match &self.state {
            PortLifecycleState::Listening { endpoint } => Some(endpoint.port),
            PortLifecycleState::Reserved | PortLifecycleState::Exited { .. } => None,
        }
    }

    /// Returns `true` only when a listener is confirmed.
    #[must_use]
    pub const fn is_listening(&self) -> bool {
        matches!(self.state, PortLifecycleState::Listening { .. })
    }

    /// Returns the openable URL **only** when a listener is confirmed.
    #[must_use]
    pub fn open_url(&self) -> Option<String> {
        match &self.state {
            PortLifecycleState::Listening { endpoint } => Some(endpoint.open_url()),
            PortLifecycleState::Reserved | PortLifecycleState::Exited { .. } => None,
        }
    }

    /// Converts this reservation into a headless [`WorktreePortBadge`] snapshot for UI display.
    #[must_use]
    pub fn to_badge(&self) -> WorktreePortBadge {
        WorktreePortBadge {
            worktree_id: self.worktree_id.clone(),
            run_id: self.run_id,
            service_label: self.service_label.clone(),
            configured_offset: self.configured_offset,
            configured_port: self.configured_port,
            active_port: self.active_port(),
            open_url: self.open_url(),
            state: self.state.clone(),
        }
    }
}

/// UI-ready snapshot of a worktree service's configured vs. active listening port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreePortBadge {
    /// Worktree owning the service.
    pub worktree_id: WorktreeId,
    /// Run identifier that produced this badge.
    pub run_id: u64,
    /// Human-readable service label.
    pub service_label: String,
    /// Configured port offset for this worktree.
    pub configured_offset: u16,
    /// Configured target port (`base_port + configured_offset`), if declared.
    pub configured_port: Option<u16>,
    /// Confirmed actual listening port (`Some` only when [`PortLifecycleState::Listening`]).
    pub active_port: Option<u16>,
    /// Openable URL (`Some` only when listener is confirmed).
    pub open_url: Option<String>,
    /// Lifecycle state.
    pub state: PortLifecycleState,
}

impl WorktreePortBadge {
    /// Returns `true` when the service listener is confirmed active.
    #[must_use]
    pub const fn is_listening(&self) -> bool {
        matches!(self.state, PortLifecycleState::Listening { .. })
    }

    /// Returns `true` only when a listener is confirmed and an openable URL is available.
    #[must_use]
    pub const fn can_open(&self) -> bool {
        self.is_listening() && self.open_url.is_some()
    }

    /// Returns whether the active listening port matches the configured port when both are known.
    #[must_use]
    pub const fn active_matches_configured(&self) -> Option<bool> {
        match (self.configured_port, self.active_port) {
            (Some(cfg), Some(active)) => Some(cfg == active),
            _ => None,
        }
    }

    /// Formats a concise badge label distinguishing configured offset/port from active port.
    #[must_use]
    pub fn label(&self) -> String {
        match (&self.state, self.configured_port, self.active_port) {
            (PortLifecycleState::Listening { .. }, Some(cfg), Some(active)) if cfg == active => {
                format!(":{active} · listening")
            }
            (PortLifecycleState::Listening { .. }, Some(cfg), Some(active)) => {
                format!("cfg :{cfg} · active :{active}")
            }
            (PortLifecycleState::Listening { .. }, None, Some(active)) => {
                if self.configured_offset > 0 {
                    format!("+{} · :{active}", self.configured_offset)
                } else {
                    format!(":{active} · listening")
                }
            }
            (PortLifecycleState::Reserved, Some(cfg), _) => {
                format!("cfg :{cfg} · starting")
            }
            (PortLifecycleState::Reserved, None, _) => {
                format!("offset +{} · starting", self.configured_offset)
            }
            (PortLifecycleState::Exited { .. }, Some(cfg), _) => {
                format!("cfg :{cfg} · exited")
            }
            (PortLifecycleState::Exited { .. }, None, _) => {
                format!("offset +{} · exited", self.configured_offset)
            }
            (PortLifecycleState::Listening { endpoint }, _, None) => {
                format!(":{} · listening", endpoint.port)
            }
        }
    }
}

/// Errors returned by [`WorktreePortRegistry`] when a reservation or listener update fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PortConflictError {
    /// Another worktree already holds the requested port offset.
    #[error(
        "port offset +{offset} for worktree `{requested_worktree}` conflicts with active run #{owner_run_id} in worktree `{owner_worktree}`"
    )]
    OffsetConflict {
        /// Worktree requesting the offset.
        requested_worktree: WorktreeId,
        /// Conflicting offset.
        offset: u16,
        /// Worktree currently owning the offset.
        owner_worktree: WorktreeId,
        /// Run ID currently owning the offset.
        owner_run_id: u64,
    },
    /// Another active process already holds the requested or listening TCP port.
    #[error(
        "port :{port} for worktree `{requested_worktree}` conflicts with active run #{owner_run_id} in worktree `{owner_worktree}`"
    )]
    PortConflict {
        /// Worktree requesting or reporting the port.
        requested_worktree: WorktreeId,
        /// Conflicting TCP port.
        port: u16,
        /// Worktree currently owning the port.
        owner_worktree: WorktreeId,
        /// Run ID currently owning the port.
        owner_run_id: u64,
    },
    /// `base_port + offset` exceeds `u16::MAX`.
    #[error("configured port overflow: base port {base_port} + offset {offset} exceeds 65535")]
    PortOverflow {
        /// Base port.
        base_port: u16,
        /// Offset.
        offset: u16,
    },
    /// Port `0` is not a valid reservable or listening service port.
    #[error("invalid service port: {port}")]
    InvalidPort {
        /// Invalid port number.
        port: u16,
    },
    /// The same `(worktree_id, run_id)` pair is already registered.
    #[error("run #{run_id} in worktree `{worktree_id}` already has an active port reservation")]
    DuplicateRunReservation {
        /// Worktree identifier.
        worktree_id: WorktreeId,
        /// Duplicate run identifier.
        run_id: u64,
    },
    /// No active reservation exists for `(worktree_id, run_id)`.
    #[error("no active port reservation for run #{run_id} in worktree `{worktree_id}`")]
    ReservationNotFound {
        /// Worktree identifier.
        worktree_id: WorktreeId,
        /// Run identifier.
        run_id: u64,
    },
}

/// Deterministic, in-memory registry of active port reservations scoped by `(WorktreeId, run_id)`.
#[derive(Debug, Default, Clone)]
pub struct WorktreePortRegistry {
    reservations: BTreeMap<(WorktreeId, u64), PortReservation>,
}

impl WorktreePortRegistry {
    /// Creates an empty port registry.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            reservations: BTreeMap::new(),
        }
    }

    /// Reserves an explicit offset and optional configured port for a Run process **before** spawn.
    ///
    /// Rejects offset collisions across worktrees and port collisions across any active process
    /// without modifying or overwriting existing reservations.
    ///
    /// # Errors
    /// Returns [`PortConflictError`] if the port overflows/is invalid or conflicts with an active
    /// reservation in another worktree or process.
    pub fn reserve(
        &mut self,
        request: PortReservationRequest,
    ) -> Result<PortReservation, PortConflictError> {
        let key = (request.worktree_id.clone(), request.run_id);
        if self.reservations.contains_key(&key) {
            return Err(PortConflictError::DuplicateRunReservation {
                worktree_id: request.worktree_id,
                run_id: request.run_id,
            });
        }

        let configured_port = request.config.configured_port()?;
        let requested_offset = request.config.port_offset;

        for existing in self.reservations.values() {
            if existing.worktree_id != request.worktree_id
                && existing.configured_offset == requested_offset
            {
                return Err(PortConflictError::OffsetConflict {
                    requested_worktree: request.worktree_id,
                    offset: requested_offset,
                    owner_worktree: existing.worktree_id.clone(),
                    owner_run_id: existing.run_id,
                });
            }

            if let Some(port) = configured_port
                && (existing.configured_port == Some(port) || existing.active_port() == Some(port))
            {
                return Err(PortConflictError::PortConflict {
                    requested_worktree: request.worktree_id,
                    port,
                    owner_worktree: existing.worktree_id.clone(),
                    owner_run_id: existing.run_id,
                });
            }
        }

        let reservation = PortReservation {
            worktree_id: request.worktree_id,
            run_id: request.run_id,
            process_id: None,
            service_label: request.service_label,
            configured_offset: requested_offset,
            configured_port,
            listening: None,
            state: PortLifecycleState::Reserved,
        };
        self.reservations.insert(key, reservation.clone());
        Ok(reservation)
    }

    /// Associates an OS process ID with an active reservation.
    ///
    /// # Errors
    /// Returns [`PortConflictError::ReservationNotFound`] if no active reservation matches.
    pub fn attach_process(
        &mut self,
        worktree_id: &WorktreeId,
        run_id: u64,
        pid: u32,
    ) -> Result<(), PortConflictError> {
        let key = (worktree_id.clone(), run_id);
        let reservation = self.reservations.get_mut(&key).ok_or_else(|| {
            PortConflictError::ReservationNotFound {
                worktree_id: worktree_id.clone(),
                run_id,
            }
        })?;
        reservation.process_id = Some(pid);
        Ok(())
    }

    /// Records a confirmed listening endpoint for an active reservation.
    ///
    /// Preserves `configured_port` separately from the actual `listening` endpoint. Refuses to
    /// claim a listening port already owned by another worktree's active reservation.
    ///
    /// # Errors
    /// Returns [`PortConflictError::InvalidPort`] for port `0`,
    /// [`PortConflictError::ReservationNotFound`] if the reservation does not exist, or
    /// [`PortConflictError::PortConflict`] if another active reservation owns `endpoint.port`.
    pub fn mark_listening(
        &mut self,
        worktree_id: &WorktreeId,
        run_id: u64,
        endpoint: ListeningEndpoint,
    ) -> Result<PortReservation, PortConflictError> {
        if endpoint.port == 0 {
            return Err(PortConflictError::InvalidPort { port: 0 });
        }
        let key = (worktree_id.clone(), run_id);
        if !self.reservations.contains_key(&key) {
            return Err(PortConflictError::ReservationNotFound {
                worktree_id: worktree_id.clone(),
                run_id,
            });
        }

        for (other_key, existing) in &self.reservations {
            if other_key == &key {
                continue;
            }
            let conflicts_active = existing.active_port() == Some(endpoint.port);
            let conflicts_other_worktree_cfg = existing.worktree_id != *worktree_id
                && existing.configured_port == Some(endpoint.port);
            if conflicts_active || conflicts_other_worktree_cfg {
                return Err(PortConflictError::PortConflict {
                    requested_worktree: worktree_id.clone(),
                    port: endpoint.port,
                    owner_worktree: existing.worktree_id.clone(),
                    owner_run_id: existing.run_id,
                });
            }
        }

        let reservation = self.reservations.get_mut(&key).ok_or_else(|| {
            PortConflictError::ReservationNotFound {
                worktree_id: worktree_id.clone(),
                run_id,
            }
        })?;
        reservation.listening = Some(endpoint.clone());
        reservation.state = PortLifecycleState::Listening { endpoint };
        Ok(reservation.clone())
    }

    /// Deterministically releases a reservation on process stop, exit, or crash.
    pub fn release(&mut self, worktree_id: &WorktreeId, run_id: u64) -> Option<PortReservation> {
        self.reservations.remove(&(worktree_id.clone(), run_id))
    }

    /// Releases a reservation on process exit and returns the final `Exited` [`WorktreePortBadge`]
    /// with `active_port = None` and `open_url = None`.
    pub fn release_on_exit(
        &mut self,
        worktree_id: &WorktreeId,
        run_id: u64,
        exit_code: Option<i32>,
    ) -> Option<WorktreePortBadge> {
        let removed = self.release(worktree_id, run_id)?;
        Some(WorktreePortBadge {
            worktree_id: removed.worktree_id,
            run_id: removed.run_id,
            service_label: removed.service_label,
            configured_offset: removed.configured_offset,
            configured_port: removed.configured_port,
            active_port: None,
            open_url: None,
            state: PortLifecycleState::Exited { exit_code },
        })
    }

    /// Releases all active reservations belonging to `worktree_id`.
    pub fn release_all_for_worktree(&mut self, worktree_id: &WorktreeId) -> Vec<PortReservation> {
        let keys: Vec<(WorktreeId, u64)> = self
            .reservations
            .keys()
            .filter(|(wt, _)| wt == worktree_id)
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|key| self.reservations.remove(&key))
            .collect()
    }

    /// Returns the active reservation for `(worktree_id, run_id)`, if present.
    #[must_use]
    pub fn get(&self, worktree_id: &WorktreeId, run_id: u64) -> Option<&PortReservation> {
        self.reservations.get(&(worktree_id.clone(), run_id))
    }

    /// Returns the most recent active reservation for `worktree_id`, if any.
    #[must_use]
    pub fn active_for_worktree(&self, worktree_id: &WorktreeId) -> Option<&PortReservation> {
        self.reservations
            .iter()
            .rev()
            .find(|((wt, _), _)| wt == worktree_id)
            .map(|(_, res)| res)
    }

    /// Returns all active reservations belonging to `worktree_id`.
    #[must_use]
    pub fn reservations_for_worktree(&self, worktree_id: &WorktreeId) -> Vec<&PortReservation> {
        self.reservations
            .iter()
            .filter(|((wt, _), _)| wt == worktree_id)
            .map(|(_, res)| res)
            .collect()
    }

    /// Returns all active reservations across all worktrees.
    #[must_use]
    pub fn all_reservations(&self) -> Vec<&PortReservation> {
        self.reservations.values().collect()
    }

    /// Returns the reservation currently owning `port` (configured or active), if any.
    #[must_use]
    pub fn owner_of_port(&self, port: u16) -> Option<&PortReservation> {
        self.reservations
            .values()
            .find(|res| res.configured_port == Some(port) || res.active_port() == Some(port))
    }

    /// Returns the reservation currently owning `offset`, if any.
    #[must_use]
    pub fn owner_of_offset(&self, offset: u16) -> Option<&PortReservation> {
        self.reservations
            .values()
            .find(|res| res.configured_offset == offset)
    }

    /// Finds `preferred` (in `1..=999`) or the next free deterministic offset in `1..=999` not
    /// currently held by another worktree.
    ///
    /// Used only when no explicit [`PortOffsetConfig`] was supplied; explicit reservations always
    /// reject collisions via [`Self::reserve`].
    #[must_use]
    pub fn next_available_offset(&self, worktree_id: &WorktreeId, preferred: u16) -> Option<u16> {
        let start = if (1..=999).contains(&preferred) {
            preferred
        } else {
            1
        };
        for step in 0..999_u16 {
            let candidate = ((start - 1 + step) % 999) + 1;
            let taken_by_other = self
                .reservations
                .values()
                .any(|res| &res.worktree_id != worktree_id && res.configured_offset == candidate);
            if !taken_by_other {
                return Some(candidate);
            }
        }
        None
    }

    /// Returns the number of active reservations.
    #[must_use]
    pub fn len(&self) -> usize {
        self.reservations.len()
    }

    /// Returns `true` when no port reservations are active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reservations.is_empty()
    }
}

impl fmt::Display for WorktreePortBadge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert deterministic port registry invariants"
)]
mod tests {
    use super::*;

    fn worktree_id(name: &str) -> WorktreeId {
        serde_json::from_str(&format!("\"{name}\"")).expect("valid worktree id")
    }

    #[test]
    fn reserve_distinguishes_configured_and_active_ports_and_gates_open_url() {
        let mut registry = WorktreePortRegistry::new();
        let wt_a = worktree_id("wt-a-00000010");
        let config = PortOffsetConfig::explicit(Some(8080), 100)
            .with_offset_env_var("KOVA_PORT_OFFSET")
            .with_port_env_var("SERVER_PORT");

        let env = config.explicit_env_vars().unwrap();
        assert_eq!(env.get("KOVA_PORT_OFFSET").map(String::as_str), Some("100"));
        assert_eq!(env.get("SERVER_PORT").map(String::as_str), Some("8180"));

        let reserved = registry
            .reserve(PortReservationRequest {
                worktree_id: wt_a.clone(),
                run_id: 1,
                service_label: "Spring Boot".to_owned(),
                config,
            })
            .unwrap();
        assert_eq!(reserved.configured_port, Some(8180));
        assert_eq!(reserved.active_port(), None);
        assert_eq!(reserved.open_url(), None);
        let starting_badge = reserved.to_badge();
        assert!(!starting_badge.can_open());
        assert_eq!(starting_badge.label(), "cfg :8180 · starting");

        // App actually bound a different port (9090) than configured (8180).
        let listening = registry
            .mark_listening(
                &wt_a,
                1,
                ListeningEndpoint::new("http", "0.0.0.0", 9090, ""),
            )
            .unwrap();
        assert_eq!(listening.configured_port, Some(8180));
        assert_eq!(listening.active_port(), Some(9090));
        assert_eq!(
            listening.open_url().as_deref(),
            Some("http://127.0.0.1:9090")
        );
        let badge = listening.to_badge();
        assert!(badge.can_open());
        assert_eq!(badge.active_matches_configured(), Some(false));
        assert_eq!(badge.label(), "cfg :8180 · active :9090");
    }

    #[test]
    fn offset_and_port_conflicts_detected_before_start_without_overwriting_other_worktree() {
        let mut registry = WorktreePortRegistry::new();
        let wt_a = worktree_id("wt-a-00000001");
        let wt_b = worktree_id("wt-b-00000002");

        registry
            .reserve(PortReservationRequest {
                worktree_id: wt_a.clone(),
                run_id: 10,
                service_label: "api-a".to_owned(),
                config: PortOffsetConfig::explicit(Some(8080), 42),
            })
            .unwrap();

        // Same offset in another worktree is rejected before start.
        let offset_err = registry
            .reserve(PortReservationRequest {
                worktree_id: wt_b.clone(),
                run_id: 11,
                service_label: "api-b".to_owned(),
                config: PortOffsetConfig::explicit(Some(9000), 42),
            })
            .unwrap_err();
        assert!(matches!(
            offset_err,
            PortConflictError::OffsetConflict {
                offset: 42,
                owner_run_id: 10,
                ..
            }
        ));

        // Different offset that resolves to the same port (8122 = 8080+42 = 8000+122) is rejected.
        let port_err = registry
            .reserve(PortReservationRequest {
                worktree_id: wt_b.clone(),
                run_id: 12,
                service_label: "api-b".to_owned(),
                config: PortOffsetConfig::explicit(Some(8000), 122),
            })
            .unwrap_err();
        assert!(matches!(
            port_err,
            PortConflictError::PortConflict {
                port: 8122,
                owner_run_id: 10,
                ..
            }
        ));

        // Worktree A's reservation was never overwritten.
        assert_eq!(registry.len(), 1);
        let owner = registry.active_for_worktree(&wt_a).unwrap();
        assert_eq!(owner.run_id, 10);
        assert_eq!(owner.service_label, "api-a");
    }

    #[test]
    fn listening_port_conflict_does_not_overwrite_other_worktree() {
        let mut registry = WorktreePortRegistry::new();
        let wt_a = worktree_id("wt-a");
        let wt_b = worktree_id("wt-b");

        registry
            .reserve(PortReservationRequest {
                worktree_id: wt_a.clone(),
                run_id: 1,
                service_label: "svc-a".to_owned(),
                config: PortOffsetConfig::explicit(Some(8080), 10),
            })
            .unwrap();
        registry
            .mark_listening(&wt_a, 1, ListeningEndpoint::http_localhost(8090))
            .unwrap();

        registry
            .reserve(PortReservationRequest {
                worktree_id: wt_b.clone(),
                run_id: 2,
                service_label: "svc-b".to_owned(),
                config: PortOffsetConfig::explicit(Some(8080), 20),
            })
            .unwrap();

        let err = registry
            .mark_listening(&wt_b, 2, ListeningEndpoint::http_localhost(8090))
            .unwrap_err();
        assert!(matches!(
            err,
            PortConflictError::PortConflict {
                port: 8090,
                owner_run_id: 1,
                ..
            }
        ));
        assert_eq!(
            registry.active_for_worktree(&wt_a).unwrap().active_port(),
            Some(8090)
        );
        assert_eq!(
            registry.active_for_worktree(&wt_b).unwrap().active_port(),
            None
        );
    }

    #[test]
    fn release_on_exit_frees_ports_deterministically_for_restart_and_clears_open_url() {
        let mut registry = WorktreePortRegistry::new();
        let wt_a = worktree_id("wt-a");
        let config = PortOffsetConfig::explicit(Some(8080), 15);

        registry
            .reserve(PortReservationRequest {
                worktree_id: wt_a.clone(),
                run_id: 1,
                service_label: "svc".to_owned(),
                config: config.clone(),
            })
            .unwrap();
        registry
            .mark_listening(&wt_a, 1, ListeningEndpoint::http_localhost(8095))
            .unwrap();

        let exited_badge = registry.release_on_exit(&wt_a, 1, Some(137)).unwrap();
        assert!(!exited_badge.can_open());
        assert_eq!(exited_badge.active_port, None);
        assert_eq!(exited_badge.open_url, None);
        assert!(registry.is_empty());

        // Immediate restart with the same offset and port succeeds.
        let restarted = registry
            .reserve(PortReservationRequest {
                worktree_id: wt_a,
                run_id: 2,
                service_label: "svc".to_owned(),
                config,
            })
            .unwrap();
        assert_eq!(restarted.run_id, 2);
        assert_eq!(restarted.configured_port, Some(8095));
    }

    #[test]
    fn explicit_config_does_not_invent_framework_env_vars() {
        let wt = worktree_id("wt-explicit-000000ff");
        let cfg = PortOffsetConfig::for_worktree(&wt, Some(8080));
        let env = cfg.explicit_env_vars().unwrap();
        assert_eq!(env.len(), 1);
        assert!(env.contains_key(DEFAULT_PORT_OFFSET_ENV_VAR));
        assert!(!env.contains_key("SERVER_PORT"));
        assert!(!env.contains_key("PORT"));
    }

    #[test]
    fn overflow_and_zero_port_are_rejected() {
        let mut registry = WorktreePortRegistry::new();
        let wt = worktree_id("wt-overflow");
        let overflow = registry.reserve(PortReservationRequest {
            worktree_id: wt.clone(),
            run_id: 1,
            service_label: "svc".to_owned(),
            config: PortOffsetConfig::explicit(Some(65_500), 100),
        });
        assert!(matches!(
            overflow,
            Err(PortConflictError::PortOverflow { .. })
        ));

        let zero = registry.reserve(PortReservationRequest {
            worktree_id: wt,
            run_id: 2,
            service_label: "svc".to_owned(),
            config: PortOffsetConfig::explicit(Some(0), 10),
        });
        assert!(matches!(
            zero,
            Err(PortConflictError::InvalidPort { port: 0 })
        ));
    }
}
