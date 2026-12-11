//! Typed failures of the worker transport and execution primitives.

use crate::engine::error::EngineError;
use awman_wsp::codes;

/// Shared ownership keeps cloned worker results attached to the original cause.
/// Equality for an engine cause is identity, rather than rendered message text.
#[derive(Clone, Debug)]
pub struct WorkerEngineSource(std::sync::Arc<EngineError>);
impl std::fmt::Display for WorkerEngineSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}
impl std::error::Error for WorkerEngineSource {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}
impl PartialEq for WorkerEngineSource {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for WorkerEngineSource {}

#[derive(Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkerEngineError {
    #[error("{0}")]
    Engine(#[source] WorkerEngineSource),
    #[error("{message}")]
    Context { code: &'static str, message: String },
    /// `409 lease_lost`: the lease expired and was re-issued. The caller must
    /// stop the run, cancel its containers and discard its result.
    #[error("the work server reports the lease was lost")]
    LeaseLost,
    /// `409 taken`: another worker claimed the item first.
    #[error("the work item was taken by another worker")]
    Taken,
    /// `409 ineligible`: the item no longer matches this worker.
    #[error("the work item is not eligible for this worker")]
    Ineligible,
    /// The refresh token was refused: the link was revoked. Running leases
    /// of this server must be cancelled and claiming must stop.
    #[error("the work server link was revoked")]
    LinkRevoked,
    #[error("git {operation} to {remote}: authentication failed")]
    GitAuth { operation: String, remote: String },
    /// No (valid) response from the server; safe to retry.
    #[error("work server transport failed")]
    Transport(String),
    #[error("work server returned HTTP {status}")]
    Server {
        status: u16,
        code: String,
        message: String,
    },
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Io(String),
}

// Upstream codes and messages are untrusted and may echo credentials.
impl std::fmt::Debug for WorkerEngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl From<EngineError> for WorkerEngineError {
    fn from(error: EngineError) -> Self {
        Self::Engine(WorkerEngineSource(std::sync::Arc::new(error)))
    }
}

impl WorkerEngineError {
    pub fn engine_error(&self) -> Option<&EngineError> {
        match self {
            Self::Engine(source) => Some(&source.0),
            _ => None,
        }
    }
    pub fn code(&self) -> &str {
        match self {
            Self::Engine(source) => source.0.code(),
            Self::Context { code, .. } => code,
            Self::GitAuth { .. } => "git_auth_failed",
            _ => "setup_failed",
        }
    }
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Engine(source) => source.0.exit_code(),
            _ => 1,
        }
    }
    pub fn stage(&self) -> &'static str {
        match self {
            // An engine cause reaches a worker only from lease provisioning or
            // checkout, before any agent step runs: never report it as `step`.
            Self::Engine(source) => match source.0.stage() {
                "step" => "setup",
                stage => stage,
            },
            Self::Context { .. } | Self::Invalid(_) => "preflight",
            Self::GitAuth { .. } => "git_auth",
            _ => "setup",
        }
    }

    /// Whether repeating the same request may succeed (transport failures
    /// and server errors). Fencing, eligibility and revocation never are.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Server { status, .. } => *status >= 500 || *status == 429,
            _ => false,
        }
    }
}

impl From<awman_wsp::Error> for WorkerEngineError {
    fn from(error: awman_wsp::Error) -> Self {
        use awman_wsp::Error as E;
        match error {
            E::LinkRevoked => Self::LinkRevoked,
            E::Conflict { code, .. } if code == codes::LEASE_LOST => Self::LeaseLost,
            E::Conflict { code, .. } if code == codes::TAKEN => Self::Taken,
            E::Conflict { code, .. } if code == codes::INELIGIBLE => Self::Ineligible,
            E::Conflict { code, message } => Self::Server {
                status: 409,
                code,
                message,
            },
            E::Server {
                status,
                code,
                message,
            } => Self::Server {
                status: status.as_u16(),
                code,
                message,
            },
            E::Transport(_) => Self::Transport("request failed".into()),
            #[allow(unreachable_patterns)]
            other => match other.to_string() {
                text if text.contains("terminal transport") => Self::Transport(text),
                text => Self::Invalid(text),
            },
        }
    }
}

#[cfg(test)]
mod stage_tests {
    use super::*;

    /// A generic engine cause during lease provisioning or checkout is a
    /// setup failure on the work server, never a failed agent step; typed
    /// refusals and image causes keep their own stage.
    #[test]
    fn engine_causes_are_never_reported_as_an_agent_step() {
        let generic = WorkerEngineError::from(EngineError::Git("probe failed".into()));
        assert_eq!(generic.stage(), "setup");
        assert!(generic.engine_error().is_some());
        let refusal = WorkerEngineError::from(EngineError::UnknownAgent {
            name: "missing".into(),
            first_party: vec![],
            custom: vec![],
            notes: vec![],
        });
        assert_eq!(refusal.stage(), "preflight");
        let cancelled = WorkerEngineError::from(EngineError::ImageAcquisitionCancelled);
        assert_eq!((cancelled.stage(), cancelled.exit_code()), ("setup", 130));
    }
}
