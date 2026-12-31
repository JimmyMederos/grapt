//! Settling a form whose asker did not wait for it. Nobody is left to observe
//! the settlement and pass it on, so what it tells the Session is recorded in
//! the transaction that settles the form: both happen, once, or neither does.

use super::{FormError, FormService};
use crate::form::catalog::ASYNC_DELIVERY;
use crate::{EventStore, GovernedTransaction, HeldWriters};
use grapt_types::{CasOutcome, EventId, FormId, SessionId};
use serde_json::{json, Value};

/// How one form is settled, and as which event.
#[derive(Debug, Clone, Copy)]
pub struct Settlement<'a> {
    pub event: &'a EventId,
    pub form: &'a FormId,
    /// The Session that must own the form; another's is not live here.
    pub session: &'a SessionId,
    /// `None` settles the form without an answer.
    pub answer: Option<&'a Value>,
    pub created_ms: i64,
}

impl FormService {
    /// Settle a form and record what that tells its Session, in one
    /// transaction. `tell` runs only for the settlement that wins; an error
    /// it returns leaves the form open.
    pub fn settle_and_tell_on<E: From<FormError>>(
        store: &mut EventStore,
        settlement: Settlement<'_>,
        tell: impl FnOnce(&GovernedTransaction<'_>, &HeldWriters) -> Result<(), E>,
    ) -> Result<CasOutcome, E> {
        let Settlement {
            event,
            form,
            session,
            answer,
            created_ms,
        } = settlement;
        let held = store.held_writers();
        let tx = store.governed_transaction().map_err(FormError::from)?;
        let owned = Self::read_row(&tx, form)?
            .filter(|row| row.session.as_deref() == Some(session.as_str()));
        let Some(row) = owned else {
            return Ok(CasOutcome::NotLive);
        };
        if row.status.is_terminal() {
            return Ok(CasOutcome::AlreadyTerminal);
        }
        let mut data = json!({"id": form.as_str(), "sessionID": session.as_str()});
        let kind = match answer {
            Some(answer) => {
                data["answer"] = answer.clone();
                "form.replied"
            }
            None => "form.cancelled",
        };
        Self::append(&tx, &held, session, event, kind, &data, created_ms)?;
        tell(&tx, &held)?;
        tx.commit().map_err(FormError::from)?.discard();
        Ok(CasOutcome::Applied)
    }
}

/// SQL that holds for a row `f` of `form_request` whose asker waits for it.
/// The creation event alone says otherwise.
pub fn waited_for_sql() -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM event e
            WHERE e.aggregate_family = 'session' AND e.aggregate_id = f.session_id
              AND e.type = 'form.created.1'
              AND CASE WHEN typeof(e.data) = 'text' AND json_valid(e.data)
                       THEN json_extract(e.data, '$.form.id') = f.id
                        AND json_extract(e.data, '$.form.metadata.delivery') = '{ASYNC_DELIVERY}'
                  END)"
    )
}
