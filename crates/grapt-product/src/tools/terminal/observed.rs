//! Record process completion before releasing its ephemeral handle.
//! Copyright 2025 OpenAI. Apache-2.0; Modified by Grapt:
//! session-owned durable facts and bounded native outcomes.
use super::*;
use grapt_store::event::session_terminal::{TerminalFact, TerminalState};
use grapt_types::DeterministicAuthorities;

pub(super) struct History {
    gateway: InboxGateway,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
}
impl History {
    #[cfg(windows)]
    pub fn observed_ms(&self) -> Option<u64> {
        u64::try_from(self.clock.now().as_millis()).ok()
    }

    pub fn new(gateway: InboxGateway, ids: Arc<OsRandomIds>, clock: Arc<SystemClock>) -> Self {
        Self {
            gateway,
            ids,
            clock,
        }
    }
    pub async fn record(
        &self,
        session: &SessionId,
        operation: &OperationId,
        state: TerminalState,
        cleanup_error: Option<String>,
    ) -> Result<(), HistoryError> {
        let fact = TerminalFact::new(session.clone(), operation.clone(), state, cleanup_error)?;
        let clock = Arc::clone(&self.clock);
        let ids = Arc::clone(&self.ids);
        // The terminal owner elects the Session writer and appends a Full observation.
        self.gateway
            .exclusive(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                grapt_session::terminal::record(inbox.store_mut(), &authorities, &fact)
            })
            .await??;
        Ok(())
    }
    /// Save a command's end. Once its Session is erased there is nothing left
    /// to save it to, and no later try could: that is settled as well.
    async fn record_end(
        &self,
        entry: &Entry,
        state: TerminalState,
        cleanup_error: Option<String>,
    ) -> Result<EndRecord, HistoryError> {
        let saved = self.record(&entry.session, &entry.operation, state, cleanup_error);
        let Err(error) = saved.await else {
            return Ok(EndRecord::Recorded);
        };
        let session = entry.session.clone();
        let found = self
            .gateway
            .read_store(move |store| grapt_session::SessionStore::over(store).record(&session))
            .await?;
        match found {
            Err(grapt_session::SessionStoreError::Unknown { .. }) => Ok(EndRecord::NotRequired),
            Ok(_) | Err(_) => Err(error),
        }
    }
    pub async fn missing(
        &self,
        session: &SessionId,
        operation: &OperationId,
    ) -> Result<Option<String>, HistoryError> {
        let owned_session = session.clone();
        let owned_operation = operation.clone();
        let fact = self
            .gateway
            .read_store(move |store| {
                grapt_session::terminal::latest(store, &owned_session, &owned_operation)
            })
            .await??;
        let Some(fact) = fact else {
            return Ok(None);
        };
        let state = if fact.state() == &TerminalState::Starting {
            let state = TerminalState::Lost { reason: "the owning process registry no longer retains this command; no process exit was recorded".into() };
            self.record(session, operation, state.clone(), None).await?;
            state
        } else {
            fact.state().clone()
        };
        let reason = match state {
            TerminalState::Starting => return Err(HistoryError::OwnerNotSettled),
            TerminalState::Exited { code } => format!("terminal exited with status {code}"),
            TerminalState::TimedOut => "terminal timed out".into(),
            TerminalState::Cancelled => "terminal was cancelled".into(),
            TerminalState::NotStarted { reason } => format!("terminal command did not start: {reason}"),
            TerminalState::Lost { reason } => format!("terminal handle was lost: {reason}; process status is unknown; do not replay the command"),
        };
        let cleanup = fact
            .cleanup_error()
            .map(|e| format!("; cleanup was unconfirmed: {e}"))
            .unwrap_or_default();
        Ok(Some(format!("{reason}{cleanup}; its live output handle is no longer retained; no input was delivered. Use history({{}}) for previously captured output.")))
    }
}

impl Entry {
    pub(super) async fn persist_end(&self) {
        let Some(history) = &self.history else {
            return;
        };
        let _ending = match self.ending.acquire().await {
            Ok(permit) => permit,
            Err(error) => {
                lock(&self.observation).persistence_error =
                    Some(Arc::new(CleanupFailure::PersistenceOwnerClosed(error)));
                return;
            }
        };
        let (state, cleanup) = {
            let data = lock(&self.observation);
            if data.end_record.is_settled() || !data.supervision.is_settled() {
                return;
            }
            let Some(exit) = &data.exit else {
                return;
            };
            let state = match exit {
                ShellTerminal::Exited(code) => TerminalState::Exited { code: *code },
                ShellTerminal::TimedOut => TerminalState::TimedOut,
                ShellTerminal::Cancelled => TerminalState::Cancelled,
                ShellTerminal::Failed(reason) if data.supervision == Supervision::NotStarted => {
                    TerminalState::NotStarted {
                        reason: reason.clone(),
                    }
                }
                ShellTerminal::Failed(reason) => TerminalState::Lost {
                    reason: reason.clone(),
                },
            };
            (
                state,
                data.cleanup_error.as_deref().map(ToString::to_string),
            )
        };
        let result = history.record_end(self, state, cleanup).await;
        let mut data = lock(&self.observation);
        match result {
            Ok(end) => {
                data.end_record = end;
                data.persistence_error = None;
            }
            Err(error) => {
                data.persistence_error = Some(Arc::new(CleanupFailure::Persistence(error)))
            }
        }
    }
}

impl TerminalRegistry {
    pub(super) async fn persist_completed(&self) {
        // Snapshot bounded owners before waiting for storage. Failed starts
        // have no returned output handle that could otherwise retry this save.
        let entries: Vec<_> = {
            let entries = lock(&self.entries);
            entries
                .by_id
                .values()
                .chain(entries.quarantine.iter())
                .cloned()
                .collect()
        };
        for entry in entries {
            entry.persist_end().await;
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum HistoryError {
    #[error("{0}")]
    Payload(#[from] grapt_store::event::session_tool_terminal::PayloadError),
    #[error("{0}")]
    Writer(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Observation(#[from] grapt_session::terminal::TerminalError),
    #[error("terminal recovery did not settle its lost owner")]
    OwnerNotSettled,
}
