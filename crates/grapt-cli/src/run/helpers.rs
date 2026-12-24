//! Usage and cost of the helper Sessions a JSONL run's turns called.
//!
//! A helper bills in its own Session, so the run's own rows never carry it.
//! Each completed helper step is emitted once, under the helper's `sessionID`
//! and without its content, which stays in that Session.

use std::collections::BTreeSet;

use grapt_api::wire::{BoundedVec, SessionMessageInfoDto as Message};
use grapt_schema::Required;
use grapt_types::{MessageId, SessionId};

use super::MAX_ADMISSION_PAGES;
use crate::{ApiClient, ApiClientError};

/// The descendants the service follows for one turn's shared cost.
const MAX_HELPERS: usize = 128;

#[derive(Debug, thiserror::Error)]
pub(super) enum HelperReadError {
    #[error("{0}")]
    Api(#[from] ApiClientError),
    #[error("more than {MAX_HELPERS} helper sessions")]
    Helpers,
    #[error("a helper listing or history exceeds {MAX_ADMISSION_PAGES} pages")]
    Pages,
}

/// Usage rows not yet emitted, by helper, and the first read that failed.
#[derive(Default)]
pub(super) struct Unread {
    pub(super) rows: Vec<(SessionId, Vec<Message>)>,
    pub(super) failure: Option<HelperReadError>,
}

struct Helper {
    session: SessionId,
    created: f64,
}

#[derive(Default)]
pub(super) struct HelperUsage {
    /// When the first prompt was admitted; nothing before it is this run's.
    since: Option<f64>,
    emitted: BTreeSet<MessageId>,
}

impl HelperUsage {
    pub(super) fn begin(&mut self, admitted: f64) {
        self.since.get_or_insert(admitted);
    }

    /// Every descendant's completed steps since the first prompt that were not
    /// returned before. A failed read is retried by the next call.
    pub(super) async fn unread(&mut self, client: &ApiClient, root: &SessionId) -> Unread {
        let mut unread = Unread::default();
        let Some(since) = self.since else {
            return unread;
        };
        let mut family = vec![root.clone()];
        let mut next = 0;
        while let Some(parent) = family.get(next).cloned() {
            next += 1;
            let helpers = match children(client, &parent).await {
                Ok(helpers) => helpers,
                Err(error) => {
                    unread.failure.get_or_insert(error);
                    continue;
                }
            };
            for helper in helpers {
                if family.contains(&helper.session) {
                    continue;
                }
                if family.len() > MAX_HELPERS {
                    unread.failure.get_or_insert(HelperReadError::Helpers);
                    return unread;
                }
                family.push(helper.session.clone());
                match self.steps(client, &helper, since).await {
                    Ok(steps) => {
                        let (ids, rows): (Vec<_>, Vec<_>) = steps.into_iter().unzip();
                        self.emitted.extend(ids);
                        if !rows.is_empty() {
                            unread.rows.push((helper.session, rows));
                        }
                    }
                    Err(error) => {
                        unread.failure.get_or_insert(error);
                    }
                }
            }
        }
        unread
    }

    /// `helper`'s own completed steps, newest first. A helper that began with
    /// its parent's conversation holds copies of steps the parent already paid
    /// for, all older than the helper itself.
    async fn steps(
        &self,
        client: &ApiClient,
        helper: &Helper,
        since: f64,
    ) -> Result<Vec<(MessageId, Message)>, HelperReadError> {
        let since = since.max(helper.created);
        let mut steps = Vec::new();
        let mut page = client.messages(&helper.session).await?;
        for _page in 0..MAX_ADMISSION_PAGES {
            for row in page.data().get().as_slice() {
                let Message::Assistant(step) = row else {
                    continue;
                };
                let (id, time) = (step.id().get().as_inner(), step.time().get());
                if time.created().get().as_f64() < since || self.emitted.contains(id) {
                    return Ok(steps);
                }
                if time.completed().as_present().is_some() {
                    let mut step = step.clone();
                    step.content = Required::new(
                        BoundedVec::try_new(Vec::new()).map_err(|_| ApiClientError::Encode)?,
                    );
                    steps.push((id.clone(), Message::Assistant(step)));
                }
            }
            let Some(next) = page.cursor().get().next().as_value() else {
                return Ok(steps);
            };
            page = client.messages_at(&helper.session, next.as_str()).await?;
        }
        Err(HelperReadError::Pages)
    }
}

async fn children(client: &ApiClient, parent: &SessionId) -> Result<Vec<Helper>, HelperReadError> {
    let mut helpers = Vec::new();
    let mut page = client.child_sessions(parent).await?;
    for _page in 0..MAX_ADMISSION_PAGES {
        helpers.extend(page.data().get().as_slice().iter().map(|child| {
            Helper {
                session: child.id().get().as_inner().clone(),
                created: child
                    .time()
                    .get()
                    .created()
                    .as_present()
                    .map_or(0.0, |at| at.as_f64()),
            }
        }));
        let Some(next) = page.cursor().get().next().as_value() else {
            return Ok(helpers);
        };
        page = client.sessions_at(next.as_str()).await?;
    }
    Err(HelperReadError::Pages)
}
