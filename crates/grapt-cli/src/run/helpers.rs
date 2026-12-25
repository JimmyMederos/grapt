//! Usage and cost of the helper Sessions a JSONL run's turns called.
//!
//! A helper bills in its own Session, so the run's own rows never carry it.
//! Each completed helper step is emitted once, under the helper's `sessionID`
//! and without its content, which stays in that Session.
//!
//! A helper is this run's when a turn of this run, or of one of its helpers,
//! started it, or gave it more work with `followup_task`. The Session may hold
//! older helpers, still running or not; their usage belongs to earlier runs.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;

use grapt_api::wire::{
    BoundedVec, SessionMessageAssistantDto as Step,
    SessionMessageAssistantDtoContentItem as Content, SessionMessageAssistantToolDto as Tool,
    SessionMessageAssistantToolDtoState as ToolState, SessionMessageInfoDto as Message,
};
use grapt_schema::Required;
use grapt_types::{MessageId, SessionId};
use tokio::time::Instant;

use crate::{ApiClient, ApiClientError};

/// The descendants the service follows for one turn's shared cost.
const MAX_HELPERS: usize = 128;

/// The requests one pass may send, across every helper it reads.
const MAX_REQUESTS: usize = 512;

/// How long one pass may take. Usage is a report about the run, so a service
/// that stopped answering must not hold the run's own answer back for long.
const PASS_ALLOWANCE: Duration = Duration::from_secs(20);

/// The tool that gives an existing helper more work.
const FOLLOWUP_TOOL: &str = "followup_task";

#[derive(Debug, thiserror::Error)]
pub(super) enum HelperReadError {
    #[error("{0}")]
    Api(#[from] ApiClientError),
    #[error("more than {MAX_HELPERS} helper sessions")]
    Helpers,
    #[error("reading them took more than {MAX_REQUESTS} requests")]
    Requests,
    #[error("reading them took more than {} seconds", PASS_ALLOWANCE.as_secs())]
    Deadline,
}

impl HelperReadError {
    /// Whether the service answered, about one Session, that it cannot serve
    /// it. Anything else would fail the next request too.
    fn about_one_session(&self) -> bool {
        matches!(self, Self::Api(error) if error.refused_status().is_some())
    }
}

/// Usage rows not yet emitted, by helper, and the first read that failed.
#[derive(Default)]
pub(super) struct Unread {
    pub(super) rows: Vec<(SessionId, Vec<Message>)>,
    pub(super) failure: Option<HelperReadError>,
}

/// A Session of this run, and when its work for this run began.
struct Member {
    session: SessionId,
    from: f64,
}

/// The newest step already emitted for one helper. A Session's steps follow
/// each other, so this and everything before it was emitted.
struct Mark {
    created: f64,
    id: MessageId,
}

#[derive(Default)]
pub(super) struct HelperUsage {
    /// When the first prompt was admitted; nothing before it is this run's.
    since: Option<f64>,
    /// Whether a turn of this run called a tool: only then can it have a helper.
    called_tool: bool,
    /// Helpers this run gave more work, by when it first did.
    continued: BTreeMap<SessionId, f64>,
    emitted: BTreeMap<SessionId, Mark>,
    /// The newest step of any helper whose mark was dropped for its age.
    floor: f64,
}

/// One bounded read of every helper.
struct Pass<'a> {
    client: &'a ApiClient,
    until: Instant,
    requests: usize,
}

impl Pass<'_> {
    async fn read<T>(
        &mut self,
        request: impl Future<Output = Result<T, ApiClientError>>,
    ) -> Result<T, HelperReadError> {
        if self.requests == MAX_REQUESTS {
            return Err(HelperReadError::Requests);
        }
        self.requests += 1;
        tokio::time::timeout_at(self.until, request)
            .await
            .map_err(|_elapsed| HelperReadError::Deadline)?
            .map_err(HelperReadError::Api)
    }

    /// The helpers `parent` started since its work for this run began, newest
    /// first. The listing is ordered by a time never before the creation, so
    /// it is read only as far as the first helper too old by it.
    async fn started(&mut self, parent: &Member) -> Result<Vec<Member>, HelperReadError> {
        let client = self.client;
        let mut helpers = Vec::new();
        let mut page = self.read(client.child_sessions(&parent.session)).await?;
        loop {
            for child in page.data().get().as_slice() {
                let time = child.time().get();
                let updated = time.updated().get().as_f64();
                if updated < parent.from {
                    return Ok(helpers);
                }
                let created = time
                    .created()
                    .as_present()
                    .map_or(updated, |created| created.as_f64());
                if created >= parent.from {
                    helpers.push(Member {
                        session: child.id().get().as_inner().clone(),
                        from: created,
                    });
                }
            }
            let Some(next) = page.cursor().get().next().as_value() else {
                return Ok(helpers);
            };
            page = self.read(client.sessions_at(next.as_str())).await?;
        }
    }
}

impl HelperUsage {
    pub(super) fn begin(&mut self, admitted: f64) {
        self.since.get_or_insert(admitted);
    }

    /// Note what a step of the run's own Session called, if it is this run's.
    pub(super) fn observe(&mut self, step: &Step) {
        let created = step.time().get().created().get().as_f64();
        if self.since.is_some_and(|since| created >= since) {
            self.follow(step);
        }
    }

    pub(super) fn may_exist(&self) -> bool {
        self.called_tool
    }

    fn follow(&mut self, step: &Step) {
        for item in step.content().get().as_slice() {
            let Content::Tool(tool) = item else {
                continue;
            };
            self.called_tool = true;
            let Some(helper) = given_more_work(tool) else {
                continue;
            };
            let asked = tool.time().get().created().get().as_f64();
            // Steps arrive newest first, so a later call is seen before the first.
            self.continued
                .entry(helper)
                .and_modify(|at| *at = at.min(asked))
                .or_insert(asked);
            if self.continued.len() > MAX_HELPERS {
                let oldest = self
                    .continued
                    .iter()
                    .min_by(|(_, left), (_, right)| left.total_cmp(right))
                    .map(|(helper, _)| helper.clone());
                self.continued
                    .retain(|held, _| Some(held) != oldest.as_ref());
            }
        }
    }

    /// Every step this run's helpers completed that was not returned before. A
    /// failed read is retried by the next call.
    pub(super) async fn unread(&mut self, client: &ApiClient, root: &SessionId) -> Unread {
        let mut unread = Unread::default();
        let Some(since) = self.since else {
            return unread;
        };
        let mut pass = Pass {
            client,
            until: Instant::now() + PASS_ALLOWANCE,
            requests: 0,
        };
        let root = Member {
            session: root.clone(),
            from: since,
        };
        if let Err(error) = self.walk(&mut pass, root, &mut unread).await {
            unread.failure.get_or_insert(error);
        }
        unread
    }

    /// Read the newest helper first and its own helpers next, so a bound cuts
    /// off the oldest work rather than what is running now.
    async fn walk(
        &mut self,
        pass: &mut Pass<'_>,
        root: Member,
        unread: &mut Unread,
    ) -> Result<(), HelperReadError> {
        let mut seen = BTreeSet::from([root.session.clone()]);
        let mut open = pass.started(&root).await?;
        open.reverse();
        loop {
            // A helper of an earlier run is listed only among old ones; the
            // call that gave it more work names it. What this run started
            // itself comes first, as it counts from its beginning.
            let next = open.pop().or_else(|| {
                let (session, from) = self
                    .continued
                    .iter()
                    .find(|(helper, _)| !seen.contains(*helper))?;
                Some(Member {
                    session: session.clone(),
                    from: *from,
                })
            });
            let Some(helper) = next else {
                return Ok(());
            };
            if !seen.insert(helper.session.clone()) {
                continue;
            }
            if seen.len() > MAX_HELPERS + 1 {
                return Err(HelperReadError::Helpers);
            }
            match self.steps(pass, &helper).await {
                Ok(rows) if rows.is_empty() => {}
                Ok(rows) => unread.rows.push((helper.session.clone(), rows)),
                Err(error) if error.about_one_session() => {
                    unread.failure.get_or_insert(error);
                    continue;
                }
                Err(error) => return Err(error),
            }
            match pass.started(&helper).await {
                Ok(helpers) => open.extend(helpers.into_iter().rev()),
                Err(error) if error.about_one_session() => {
                    unread.failure.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// `helper`'s own completed steps not returned before, newest first.
    ///
    /// A helper that began with its parent's conversation holds copies of steps
    /// the parent already paid for, under new ids but at their original times:
    /// all had completed by the time the helper was made, and none of its own
    /// had.
    async fn steps(
        &mut self,
        pass: &mut Pass<'_>,
        helper: &Member,
    ) -> Result<Vec<Message>, HelperReadError> {
        let client = pass.client;
        let mark = self.emitted.get(&helper.session);
        let from = match mark {
            Some(mark) => mark.created,
            None => helper.from.max(self.floor),
        };
        let mut steps = Vec::new();
        let mut page = pass.read(client.messages(&helper.session)).await?;
        'pages: loop {
            for row in page.data().get().as_slice() {
                let Message::Assistant(step) = row else {
                    continue;
                };
                let time = step.time().get();
                if time.created().get().as_f64() < from
                    || mark.is_some_and(|mark| step.id().get().as_inner() == &mark.id)
                {
                    break 'pages;
                }
                if (time.completed().as_present()).is_some_and(|at| at.as_f64() > helper.from) {
                    steps.push(step.clone());
                }
            }
            let Some(next) = page.cursor().get().next().as_value() else {
                break;
            };
            page = pass
                .read(client.messages_at(&helper.session, next.as_str()))
                .await?;
        }
        if let Some(newest) = steps.first() {
            self.mark(helper.session.clone(), newest);
        }
        let mut rows = Vec::with_capacity(steps.len());
        for mut step in steps {
            self.follow(&step);
            step.content =
                Required::new(BoundedVec::try_new(Vec::new()).map_err(|_| ApiClientError::Encode)?);
            rows.push(Message::Assistant(step));
        }
        Ok(rows)
    }

    /// Remember the newest step emitted for `helper`. Past the bound the mark
    /// untouched for longest goes, and `floor` keeps its steps from returning.
    fn mark(&mut self, helper: SessionId, newest: &Step) {
        let mark = Mark {
            created: newest.time().get().created().get().as_f64(),
            id: newest.id().get().as_inner().clone(),
        };
        self.emitted.insert(helper, mark);
        if self.emitted.len() <= MAX_HELPERS {
            return;
        }
        let oldest = self
            .emitted
            .iter()
            .min_by(|(_, left), (_, right)| left.created.total_cmp(&right.created))
            .map(|(helper, _)| helper.clone());
        if let Some(mark) = oldest.and_then(|helper| self.emitted.remove(&helper)) {
            self.floor = self.floor.max(mark.created);
        }
    }
}

/// The helper a call gave more work to, unless the call was refused.
fn given_more_work(tool: &Tool) -> Option<SessionId> {
    if tool.name().get().as_str() != FOLLOWUP_TOOL {
        return None;
    }
    let input = match tool.state().get() {
        ToolState::Running(state) => state.input().get(),
        ToolState::Completed(state) => state.input().get(),
        ToolState::Streaming(_) | ToolState::Error(_) => return None,
    };
    let input = serde_json::to_value(input).ok()?;
    input.get("target")?.as_str()?.parse().ok()
}

#[cfg(test)]
mod tests;
