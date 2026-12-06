//! Security, ownership, path-boundary, and environment-isolation policies (ADR KOVA-101).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kova_config::{ChildProcessEnvironment, ProcessBoundaryError, WorktreePathBoundary};

use super::model::{
    AgentProviderKind, CoreIdentity, HerdrError, KillConfirmation, SessionBinding, SessionKind,
    StartSessionRequest,
};
use super::protocol::TerminalSummary;

/// Verification status of Herdr Core's child-process environment isolation.
///
/// Per ADR KOVA-101, `terminal.run.env` is an override map on top of Core's login environment;
/// inherited-secret isolation defaults to [`Self::UnknownOrBlocked`] until a supported
/// sanitization mechanism passes a synthetic inherited-secret sentinel test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvIsolationStatus {
    /// Inherited environment isolation has not been proven or failed a sentinel probe.
    UnknownOrBlocked {
        /// Diagnostic reason explaining why agent launches remain blocked.
        reason: String,
    },
    /// Environment isolation passed verification (including synthetic sentinel check).
    Verified {
        /// `true` when verified through a synthetic sentinel probe.
        probe_sentinel_checked: bool,
    },
}

/// Policy enforcing environment sanitization and the ADR KOVA-101 provider isolation gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvIsolationPolicy {
    status: EnvIsolationStatus,
}

impl Default for EnvIsolationPolicy {
    fn default() -> Self {
        Self::default_blocked()
    }
}

impl EnvIsolationPolicy {
    /// Returns the default fail-closed policy (agent launches blocked until isolation is proven).
    #[must_use]
    pub fn default_blocked() -> Self {
        Self {
            status: EnvIsolationStatus::UnknownOrBlocked {
                reason: "Herdr Core inherited-environment isolation is unverified (ADR KOVA-101)"
                    .to_owned(),
            },
        }
    }

    /// Evaluates a synthetic inherited-secret sentinel probe in an isolated test Core.
    ///
    /// If `observed_child_env` contains `sentinel_name`, isolation is marked failed/blocked;
    /// otherwise isolation is marked verified.
    #[must_use]
    pub fn from_sentinel_probe(
        sentinel_name: &str,
        observed_child_env: &BTreeMap<String, String>,
    ) -> Self {
        if observed_child_env.contains_key(sentinel_name) {
            Self {
                status: EnvIsolationStatus::UnknownOrBlocked {
                    reason: format!(
                        "synthetic inherited-environment sentinel `{sentinel_name}` leaked into child process"
                    ),
                },
            }
        } else {
            Self {
                status: EnvIsolationStatus::Verified {
                    probe_sentinel_checked: true,
                },
            }
        }
    }

    /// Returns the current isolation status.
    #[must_use]
    pub const fn status(&self) -> &EnvIsolationStatus {
        &self.status
    }

    /// Returns `true` only when environment isolation has been verified.
    #[must_use]
    pub const fn is_verified(&self) -> bool {
        matches!(self.status, EnvIsolationStatus::Verified { .. })
    }

    /// Validates caller-supplied `terminal.run.env` overrides without injecting any IDE or host
    /// environment variables.
    ///
    /// Reuses KOVA-093's [`ChildProcessEnvironment::with_lookup`] with an empty host lookup so
    /// every override key is checked for validity and rejected if it looks secret-bearing.
    ///
    /// # Errors
    /// Returns [`HerdrError::EnvIsolationFailed`] when any override key is invalid or secret-like.
    pub fn sanitize_env_overrides(
        &self,
        overrides: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, HerdrError> {
        let env = ChildProcessEnvironment::with_lookup(overrides, |_| None).map_err(|error| {
            HerdrError::EnvIsolationFailed {
                reason: error.to_string(),
            }
        })?;
        Ok(env.variables().clone())
    }
}

/// Validates that `candidate_cwd` exists and resolves canonically inside `worktree_root`.
///
/// Uses KOVA-093's [`WorktreePathBoundary`] so `..` traversal and non-allowlisted symlink escapes
/// are rejected fail-closed.
///
/// # Errors
/// Returns [`HerdrError::CwdOutOfWorktree`] or [`HerdrError::InvalidRequest`] on boundary failure.
pub fn validate_worktree_cwd(
    worktree_root: &Path,
    candidate_cwd: &Path,
) -> Result<(PathBuf, PathBuf), HerdrError> {
    let boundary = WorktreePathBoundary::new(worktree_root, &[]).map_err(|error| {
        HerdrError::InvalidRequest {
            reason: error.to_string(),
        }
    })?;
    let canonical_root = boundary.root().to_path_buf();
    let canonical_cwd = boundary
        .resolve_existing(candidate_cwd)
        .map_err(|error| match error {
            ProcessBoundaryError::OutsideBoundary { path }
            | ProcessBoundaryError::UnsafeRelativePath(path) => HerdrError::CwdOutOfWorktree {
                worktree_root: canonical_root.clone(),
                observed_cwd: path,
            },
            other => HerdrError::InvalidRequest {
                reason: other.to_string(),
            },
        })?;
    if !canonical_cwd.is_dir() {
        return Err(HerdrError::InvalidRequest {
            reason: format!(
                "working directory `{}` is not a directory",
                canonical_cwd.display()
            ),
        });
    }
    Ok((canonical_root, canonical_cwd))
}

/// Validated launch parameters produced by [`validate_start_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedStartParams {
    /// Canonical owning worktree root.
    pub canonical_worktree_root: PathBuf,
    /// Canonical working directory inside `canonical_worktree_root`.
    pub canonical_cwd: PathBuf,
    /// Structured command vector to pass to `terminal.run`.
    pub argv: Vec<String>,
    /// Minimal sanitized environment overrides.
    pub env: BTreeMap<String, String>,
    /// Verified template name, if launching an `Agent`.
    pub template: Option<String>,
    /// Optional initial task for a verified template.
    pub initial_task: Option<String>,
}

/// Validates a [`StartSessionRequest`] against path, argv, provider, and environment gates.
///
/// # Errors
/// Returns:
/// - [`HerdrError::CwdOutOfWorktree`] / [`HerdrError::InvalidRequest`] for bad paths or empty `argv`
/// - [`HerdrError::ProviderBlocked`] for unverified agent templates or Codex without `--no-daemon`
/// - [`HerdrError::EnvIsolationFailed`] for unverified agent environment isolation or secret env keys
pub fn validate_start_policy(
    request: &StartSessionRequest,
    env_policy: &EnvIsolationPolicy,
) -> Result<ValidatedStartParams, HerdrError> {
    let candidate_cwd = request
        .cwd
        .as_deref()
        .unwrap_or(request.worktree_root.as_path());
    let (canonical_worktree_root, canonical_cwd) =
        validate_worktree_cwd(&request.worktree_root, candidate_cwd)?;

    let env = env_policy.sanitize_env_overrides(&request.env_overrides)?;

    match &request.kind {
        SessionKind::Shell => {
            if request.argv.is_empty() || request.argv.iter().any(String::is_empty) {
                return Err(HerdrError::InvalidRequest {
                    reason: "shell launch requires a non-empty structured argv".to_owned(),
                });
            }
            Ok(ValidatedStartParams {
                canonical_worktree_root,
                canonical_cwd,
                argv: request.argv.clone(),
                env,
                template: None,
                initial_task: None,
            })
        }
        SessionKind::Agent(spec) => {
            if !spec.verified_template || spec.template.as_deref().is_none_or(str::is_empty) {
                return Err(HerdrError::ProviderBlocked {
                    provider: spec.provider.as_str().to_owned(),
                    reason: "agent provider template/command mapping is unverified (ADR KOVA-101)"
                        .to_owned(),
                });
            }
            if spec.argv.is_empty() || spec.argv.iter().any(String::is_empty) {
                return Err(HerdrError::InvalidRequest {
                    reason: "agent launch requires a non-empty structured argv".to_owned(),
                });
            }
            if matches!(spec.provider, AgentProviderKind::Codex)
                && !spec.argv.iter().any(|arg| arg == "--no-daemon")
            {
                return Err(HerdrError::ProviderBlocked {
                    provider: spec.provider.as_str().to_owned(),
                    reason: "Codex launches must include `--no-daemon` (ADR KOVA-101)".to_owned(),
                });
            }
            if let EnvIsolationStatus::UnknownOrBlocked { reason } = env_policy.status() {
                return Err(HerdrError::EnvIsolationFailed {
                    reason: reason.clone(),
                });
            }
            Ok(ValidatedStartParams {
                canonical_worktree_root,
                canonical_cwd,
                argv: spec.argv.clone(),
                env,
                template: spec.template.clone(),
                initial_task: spec.initial_task.clone(),
            })
        }
    }
}

/// Validates that a Kova-owned [`SessionBinding`] matches the active Core identity, qualified
/// terminal address, and canonical worktree `cwd` before any mutating or read operation.
///
/// Labels (`kova.project_id`, `kova.worktree_id`) are never trusted as an authorization boundary.
///
/// # Errors
/// Returns [`HerdrError::OwnershipDenied`] or [`HerdrError::CwdOutOfWorktree`] on any mismatch.
pub fn validate_binding_ownership(
    binding: &SessionBinding,
    active_core: &CoreIdentity,
    observed_summary: Option<&TerminalSummary>,
) -> Result<(), HerdrError> {
    if &binding.terminal.core != active_core {
        return Err(HerdrError::OwnershipDenied {
            reason: format!(
                "binding `{}` belongs to core `{}` (machine={:?}, gen={}), active core is `{}` (machine={:?}, gen={})",
                binding.session_id,
                binding.terminal.core.core_id,
                binding.terminal.core.machine,
                binding.terminal.core.generation,
                active_core.core_id,
                active_core.machine,
                active_core.generation
            ),
        });
    }

    // Re-validate expected_cwd against canonical worktree_root.
    drop(validate_worktree_cwd(
        &binding.worktree_root,
        &binding.expected_cwd,
    )?);

    if let Some(summary) = observed_summary {
        let expected_qualified = binding.terminal.qualified_address();
        let observed_qualified = qualify_summary_address(summary);
        if summary.address != binding.terminal.address
            && summary.address != expected_qualified
            && observed_qualified != expected_qualified
        {
            return Err(HerdrError::OwnershipDenied {
                reason: format!(
                    "observed terminal `{observed_qualified}` does not match bound terminal `{expected_qualified}`"
                ),
            });
        }
        if let Some(expected_machine) = &binding.terminal.core.machine
            && let Some(observed_machine) = &summary.machine
            && observed_machine != expected_machine
        {
            return Err(HerdrError::OwnershipDenied {
                reason: format!(
                    "observed machine `{observed_machine}` does not match bound machine `{expected_machine}`"
                ),
            });
        }
        if let Some(observed_cwd) = &summary.cwd {
            drop(validate_worktree_cwd(&binding.worktree_root, observed_cwd)?);
        }
    }

    Ok(())
}

/// Validates that an explicit [`KillConfirmation`] matches the target [`SessionBinding`].
///
/// # Errors
/// Returns [`HerdrError::KillConfirmationMismatch`] if session ID or qualified terminal address
/// does not match exactly.
pub fn validate_kill_confirmation(
    binding: &SessionBinding,
    confirmation: &KillConfirmation,
) -> Result<(), HerdrError> {
    let expected_address = binding.terminal.qualified_address();
    if confirmation.session_id != binding.session_id
        || confirmation.terminal_address != expected_address
    {
        return Err(HerdrError::KillConfirmationMismatch {
            expected_session: binding.session_id.clone(),
            expected_address,
        });
    }
    Ok(())
}

/// Returns the qualified address for a [`TerminalSummary`], retaining its machine qualifier.
#[must_use]
pub fn qualify_summary_address(summary: &TerminalSummary) -> String {
    match &summary.machine {
        Some(machine) if !machine.is_empty() => {
            let prefix = format!("{machine}/");
            if summary.address.starts_with(&prefix) {
                summary.address.clone()
            } else {
                format!("{prefix}{}", summary.address)
            }
        }
        _ => summary.address.clone(),
    }
}
