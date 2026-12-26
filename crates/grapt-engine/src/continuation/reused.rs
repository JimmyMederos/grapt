//! Calls recorded under a provider id the Session had already recorded.
//!
//! Attempts now give a reused provider id an identity of its own before it is
//! recorded. A Session written before that may hold one id twice, and reading
//! its history as one call would refuse every later turn. Each recorded call
//! begins at its identity row, so every row naming the id belongs to the
//! newest call that began at or before it. The newest call keeps the
//! provider's id; each earlier one reads as `{id}_{seq}`, after the sequence
//! its identity was recorded at. Every reader labels the same way, so a call
//! still pairs with its own permission, identity and terminal.

use std::collections::HashMap;

use grapt_session::SessionHistoryStore;
use grapt_store::event::session_tool_terminal::{StoredTerminal, ToolTerminalFact};
use grapt_store::session_event_queries::{scoped_terminals, Scope, ScopedTerminal};
use grapt_store::EventStore;
use grapt_types::{EventSeq, SessionId, ToolCallId};

#[cfg(test)]
thread_local! {
    pub(super) static REUSED_QUERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Default, Clone)]
pub struct ReusedCalls {
    /// Each reused id's identity sequences, ascending.
    starts: HashMap<ToolCallId, Vec<u64>>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReusedCallsError {
    #[error("reused tool call identities are unreadable: {0}")]
    ReusedIdentities(#[source] grapt_session::HistoryReadError),
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
}

impl ReusedCalls {
    pub fn read(store: &EventStore, session: &SessionId) -> Result<Self, ReusedCallsError> {
        #[cfg(test)]
        REUSED_QUERIES.set(REUSED_QUERIES.get() + 1);
        let rows = SessionHistoryStore::over(store)
            .reused_calls(session)
            .map_err(ReusedCallsError::ReusedIdentities)?;
        let mut starts: HashMap<ToolCallId, Vec<u64>> = HashMap::new();
        for (call, seq) in rows {
            starts.entry(call).or_default().push(seq);
        }
        Ok(Self { starts })
    }

    /// The identity history shows for a row naming `call` at `seq`.
    pub fn label(&self, call: &ToolCallId, seq: u64) -> ToolCallId {
        let Some(starts) = self.starts.get(call) else {
            return call.clone();
        };
        let index = starts
            .partition_point(|start| *start <= seq)
            .saturating_sub(1);
        match starts.get(index) {
            Some(start) if index + 1 < starts.len() => {
                ToolCallId::new(format!("{call}_{start}")).unwrap_or_else(|| call.clone())
            }
            _ => call.clone(),
        }
    }

    /// The recorded id a shown identity was read from: an earlier call's
    /// label names its provider id, and any other identity is its own.
    pub fn recorded(&self, shown: &ToolCallId) -> ToolCallId {
        self.starts
            .iter()
            .find(|(call, starts)| {
                starts
                    .iter()
                    .any(|start| shown.as_str() == format!("{call}_{start}"))
            })
            .map_or_else(|| shown.clone(), |(call, _)| call.clone())
    }

    /// Whether `shown` is, or reads from, an id the Session recorded twice.
    pub fn involves(&self, shown: &ToolCallId) -> bool {
        self.starts.contains_key(&self.recorded(shown))
    }

    fn relabel(&self, row: &mut ScopedTerminal) {
        let seq = row.seq;
        match &mut row.terminal {
            StoredTerminal::Readable(fact) => {
                let call = self.label(fact.call(), seq);
                if call != *fact.call() {
                    *fact =
                        ToolTerminalFact::new(fact.attempt().clone(), call, fact.outcome().clone());
                }
            }
            StoredTerminal::Unreadable { call: Some(call) } => *call = self.label(call, seq),
            StoredTerminal::Unreadable { call: None } => {}
        }
    }
}

/// The model's tool terminals in a window, or of one shown call, each naming
/// the recorded call it belongs to.
pub fn model_terminals(
    store: &EventStore,
    session: &SessionId,
    (from, until): (Option<EventSeq>, Option<EventSeq>),
    target: Option<&ToolCallId>,
    max_rows: usize,
) -> Result<Vec<ScopedTerminal>, ReusedCallsError> {
    let reused = ReusedCalls::read(store, session)?;
    reused.terminals(store, session, (from, until), target, max_rows)
}

impl ReusedCalls {
    pub(super) fn terminals(
        &self,
        store: &EventStore,
        session: &SessionId,
        (from, until): (Option<EventSeq>, Option<EventSeq>),
        target: Option<&ToolCallId>,
        max_rows: usize,
    ) -> Result<Vec<ScopedTerminal>, ReusedCallsError> {
        let recorded = target.map(|target| self.recorded(target));
        let mut rows = scoped_terminals(
            store,
            session,
            from,
            until,
            Scope::Model(recorded.as_ref()),
            max_rows,
        )?;
        if self.starts.is_empty() {
            return Ok(rows);
        }
        for row in &mut rows {
            self.relabel(row);
        }
        if let Some(target) = target {
            rows.retain_mut(|row| {
                let named = match &row.terminal {
                    StoredTerminal::Readable(fact) => fact.call() == target,
                    StoredTerminal::Unreadable { call: Some(call) } => call == target,
                    // An oversized row's call cannot be read, so it stays with
                    // every call that id names.
                    StoredTerminal::Unreadable { call: None } => row.names_target,
                };
                row.names_target = named;
                named
            });
        }
        Ok(rows)
    }
}
