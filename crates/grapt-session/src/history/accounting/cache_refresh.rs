//! Calls made only to keep a Session's prompt cached: billed work that belongs
//! to no message and no Step.
use super::AccountingError;
use crate::history::accounting_model::{
    AccountingAttempt, AccountingOperation, AccountingSnapshot, MAX_ACCOUNTING_ATTEMPTS,
};
use crate::history::model::CommittedPosition;
use grapt_store::event::cache_refresh::{
    self, CacheRefreshError, RefreshEnded, RefreshStarted, ENDED_KIND, STARTED_KIND,
};
use grapt_store::event::session_message::AssistantSelection;
use grapt_types::PhysicalAttemptId;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum RefreshRowError {
    #[error("cache refresh payload is not JSON")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Payload(#[from] CacheRefreshError),
}

#[derive(Default)]
pub(super) struct Refreshes(BTreeMap<PhysicalAttemptId, Refresh>);

struct Refresh {
    started: RefreshStarted,
    opening: CommittedPosition,
    ended: Option<RefreshEnded>,
}

pub(super) fn owns(kind: &str) -> bool {
    [STARTED_KIND, ENDED_KIND].iter().any(|name| {
        kind.strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

impl Refreshes {
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn apply(
        &mut self,
        kind: &str,
        raw: &str,
        opening: CommittedPosition,
    ) -> Result<(), AccountingError> {
        let name = kind.strip_suffix(".1").ok_or(AccountingError::Unsupported(
            "unsupported cache refresh version",
        ))?;
        match name {
            STARTED_KIND => {
                let value: Value = serde_json::from_str(raw).map_err(RefreshRowError::from)?;
                let started =
                    cache_refresh::decode_started(&value).map_err(RefreshRowError::from)?;
                let refresh = Refresh {
                    started,
                    opening,
                    ended: None,
                };
                let attempt = refresh.started.attempt.clone();
                if self.0.insert(attempt, refresh).is_some() {
                    return Err(AccountingError::Conflict("cache refresh started twice"));
                }
                Ok(())
            }
            ENDED_KIND => {
                let value: Value = serde_json::from_str(raw).map_err(RefreshRowError::from)?;
                let ended = cache_refresh::decode_ended(&value).map_err(RefreshRowError::from)?;
                let refresh = self
                    .0
                    .get_mut(&ended.attempt)
                    .ok_or(AccountingError::Conflict("cache refresh ended unstarted"))?;
                if refresh.ended.replace(ended).is_some() {
                    return Err(AccountingError::Conflict("cache refresh ended twice"));
                }
                Ok(())
            }
            _ => Err(AccountingError::Unsupported(
                "unsupported cache refresh version",
            )),
        }
    }

    /// These calls are in no dispatch ledger: their own start is the durable
    /// permit to send, so they leave its coverage as it was.
    pub(super) fn append_to(
        self,
        snapshot: &mut AccountingSnapshot,
    ) -> Result<(), AccountingError> {
        if snapshot.attempts.len() + self.0.len() > MAX_ACCOUNTING_ATTEMPTS {
            return Err(AccountingError::AttemptBound(MAX_ACCOUNTING_ATTEMPTS));
        }
        for (attempt, refresh) in self.0 {
            if snapshot.attempts.iter().any(|a| a.attempt == attempt) {
                return Err(AccountingError::Conflict(
                    "Physical Attempt appears in both conversation and cache refresh accounting",
                ));
            }
            let RefreshStarted {
                agent,
                provider,
                model,
                ceiling,
                ..
            } = refresh.started;
            let usage = refresh.ended.as_ref().and_then(|end| end.usage.as_ref());
            let usage: Vec<_> = usage.map(|fact| fact.usage().clone()).into_iter().collect();
            snapshot.attempts.push(AccountingAttempt {
                attempt,
                request_cache: None,
                operation: AccountingOperation::CacheRefresh { ceiling },
                send_permitted: true,
                unbilled: refresh.ended.is_some() && usage.is_empty(),
                terminal_observed: refresh.ended.is_some(),
                step: None,
                selection: Some(AssistantSelection::new(agent, provider, model, None)),
                usage: grapt_types::usage::reconcile_usage(&usage)?,
                opening: Some(refresh.opening),
                first_block: None,
                step_terminal: None,
                completed_at: None,
            });
        }
        Ok(())
    }
}
