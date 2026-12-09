//! Why one job on the inbox writer did not produce its answer.
//!
//! The gateway's own refusal stays typed so a route can tell a full writer
//! queue, which is a transient wait, from a request the work itself refused.
use grapt_api::u3a::SessionLookupApplicationError;
use grapt_store::gateway::GatewayError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum WriterRefusal {
    /// The gateway refused or lost the job; see [`GatewayError`] for what ran.
    #[error("{0}")]
    Gateway(#[from] GatewayError),
    /// The job ran and refused.
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    SessionCreate(#[source] grapt_runtime::SessionPortError),
    #[error("{}", GatewayError::Busy)]
    SessionCreateBusy(#[source] grapt_runtime::SessionPortError),
    #[error("{0}")]
    CommittedSession(#[source] super::session_info::CommittedSessionError),
    #[error("{0}")]
    SessionRecord(#[source] grapt_runtime::SessionPortError),
}

impl WriterRefusal {
    /// The writer queue was full or the database busy: nothing ran, retry.
    pub(crate) fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Gateway(GatewayError::Busy | GatewayError::StorageStalled)
                | Self::SessionCreateBusy(_)
        )
    }

    /// Nothing ran and a later retry can succeed: a busy writer or database,
    /// or a gateway that is shutting down. None of these is the request's fault.
    pub(crate) fn is_unavailable(&self) -> bool {
        self.is_busy() || matches!(self, Self::Gateway(GatewayError::Closed))
    }

    /// An unavailable writer is a retryable 503; anything else stays a bad request.
    pub(crate) fn lookup(self) -> SessionLookupApplicationError {
        if self.is_unavailable() {
            SessionLookupApplicationError::Unavailable
        } else {
            SessionLookupApplicationError::InvalidRequest(super::support::invalid(self))
        }
    }

    /// Prefix a refusal from the job with its context; gateway refusals stay typed.
    pub(crate) fn context(self, context: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Refused(detail) => Self::Refused(context(detail)),
            unchanged @ (Self::Gateway(_)
            | Self::SessionCreate(_)
            | Self::SessionCreateBusy(_)
            | Self::CommittedSession(_)
            | Self::SessionRecord(_)) => unchanged,
        }
    }
}

impl From<String> for WriterRefusal {
    fn from(detail: String) -> Self {
        Self::Refused(detail)
    }
}

impl From<WriterRefusal> for String {
    fn from(refusal: WriterRefusal) -> Self {
        refusal.to_string()
    }
}

/// A job's own refusal. SQLite reporting another connection's lock anywhere in
/// its causes rolled the work back, so it is the same retryable wait as a busy
/// gateway, never prose a route would read as a bad request.
pub(crate) fn job_refusal(
    error: &(dyn std::error::Error + 'static),
    detail: String,
) -> WriterRefusal {
    if job_is_busy(error) {
        WriterRefusal::Gateway(GatewayError::Busy)
    } else {
        WriterRefusal::Refused(detail)
    }
}

pub(super) fn job_is_busy(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(current) = cause {
        let locked = current
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| {
                matches!(
                    code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
            });
        if locked {
            return true;
        }
        cause = current.source();
    }
    false
}

/// A gateway refusal at a session-lookup route.
pub(crate) fn lookup_refusal(error: GatewayError) -> SessionLookupApplicationError {
    WriterRefusal::Gateway(error).lookup()
}

#[cfg(test)]
mod tests;
