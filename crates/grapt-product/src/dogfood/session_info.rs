//! Session information projection, separate from application composition.
use super::application_read::ApplicationRead;
use super::usage::{aggregate_usage, CompleteUsage};
use super::{session_cost, usage::usage_float, ServerApplication, SessionMetrics};
use grapt_types::SessionId;
use serde_json::{json, Value};

/// Keep metadata storage failures typed while refusing structurally incomplete carry.
pub(crate) fn lookup(
    application: &ApplicationRead<'_, '_>,
    session: &SessionId,
) -> Result<grapt_api::u3a::SessionResponseDto, grapt_api::u3a::SessionLookupApplicationError> {
    use grapt_api::u3a::SessionLookupApplicationError as Error;
    let record = {
        let inbox = application.inbox();
        grapt_session::SessionStore::over(inbox.store()).record(session)
    }
    .map_err(|error| match error {
        grapt_session::SessionStoreError::Unknown { .. } => {
            Error::SessionNotFound(super::not_found(session))
        }
        _ => Error::Unavailable,
    })?;
    application
        .verify_session_carry_for_read(session)
        .map_err(|error| Error::InvalidRequest(super::invalid(error)))?;
    let info = application
        .session_info(&record)
        .map_err(|_| Error::Unavailable)?;
    super::decode(json!({"data": info})).map_err(|_| Error::Unavailable)
}

impl ApplicationRead<'_, '_> {
    pub(crate) fn active_session_response(
        &self,
    ) -> Result<grapt_api::u3a::SessionActiveResponseDto, String> {
        let inbox = self.inbox();
        let data: std::collections::BTreeMap<String, Value> = self
            .app()
            .executor
            .active_executions()
            .iter()
            .map(|(session, execution)| {
                (
                    session.as_str().to_owned(),
                    self.app().executor.active_state_row(
                        inbox.store().connection(),
                        session,
                        execution,
                    ),
                )
            })
            .collect();
        super::decode(json!({"data": data}))
    }
}

/// A Session a writer job just committed, with the answer projected inside
/// that same job: acknowledging it needs no second trip through the queue.
#[derive(Debug)]
pub(crate) struct CommittedSession {
    pub(crate) record: grapt_session::SessionRecord,
    info: Value,
}

impl CommittedSession {
    pub(crate) fn response(
        &self,
    ) -> Result<grapt_api::u3a::SessionResponseDto, grapt_api::u3a::InvalidRequestErrorDto> {
        super::decode(json!({"data": &self.info})).map_err(super::invalid)
    }
}

impl ServerApplication {
    /// Project `session` on the writer's own store, from inside the job that
    /// committed it. A failure still names the committed Session.
    pub(crate) fn committed_session(
        &self,
        inbox: &mut grapt_session::inbox::LentInbox<'_>,
        session: &SessionId,
    ) -> Result<CommittedSession, String> {
        let committed = |error: String| {
            format!("Session {session} was committed but its answer could not be read: {error}")
        };
        let inbox = std::cell::RefCell::new(inbox);
        let read = ApplicationRead::lent(self, &inbox);
        let record = read.get_record(session).map_err(committed)?;
        let info = read.session_info(&record).map_err(committed)?;
        Ok(CommittedSession { record, info })
    }

    pub(crate) fn session_info(
        &self,
        record: &grapt_session::SessionRecord,
    ) -> Result<Value, String> {
        let record = record.clone();
        self.read_on_writer_blocking(move |read| read.session_info(&record), |detail| detail)
    }
}

impl ApplicationRead<'_, '_> {
    fn session_metrics(&self, session: &SessionId) -> Result<SessionMetrics, String> {
        use grapt_session::history::HistoryReadError;
        let record = self.get_record(session)?;
        // A metrics shortfall never decides whether the row exists: past the
        // bound the totals are unknown, and only corruption refuses.
        let history = {
            let inbox = self.inbox();
            let store = grapt_session::SessionHistoryStore::over(inbox.store());
            match store.fold_bounded(
                session,
                self.app().metrics_bound.rows,
                self.app().metrics_bound.bytes,
            ) {
                Ok(history) => history,
                Err(HistoryReadError::WindowTooLong { .. })
                | Err(HistoryReadError::WindowDataTooLong { .. }) => {
                    let newest = store
                        .newest_commit_ms(session)
                        .map_err(|error| error.to_string())?;
                    return Ok(SessionMetrics::ExceedsBound {
                        updated_ms: newest
                            .map_or(record.created_ms, |newest| newest.max(record.created_ms)),
                    });
                }
                Err(error) => return Err(error.to_string()),
            }
        };
        let messages = history.messages().map_err(|error| error.to_string())?;
        let mut usage = Some(CompleteUsage::ZERO);
        // An unknown contribution makes the total unknown; it never becomes
        // observed zero and never makes the Session unavailable.
        for (_, observations) in history.usage_attempts() {
            usage = usage.and_then(|held| {
                let next = aggregate_usage(observations).ok()??;
                held.checked_add(next).ok()
            });
        }
        if messages.iter().any(|message| message.usage.is_empty()) {
            usage = None;
        }
        let mut latest = record.created_ms;
        for message in &messages {
            if let Some(updated_ms) = message.updated_ms {
                latest = latest.max(updated_ms);
            }
        }
        Ok(SessionMetrics::Known {
            usage,
            updated_ms: latest,
            accounting: session_cost::accounting(self, session).ok(),
        })
    }

    /// Reads whatever inbox `self` holds. Read routes call it inside a
    /// projection's snapshot; create and fork acknowledge an already committed
    /// write with it, so it never waits on reader capacity of its own.
    pub(crate) fn session_info(
        &self,
        record: &grapt_session::SessionRecord,
    ) -> Result<Value, String> {
        let metrics = self.session_metrics(&record.session)?;
        let updated_ms = match &metrics {
            SessionMetrics::Known { updated_ms, .. }
            | SessionMetrics::ExceedsBound { updated_ms } => *updated_ms,
        };
        let mut info = metadata(record, updated_ms)?;
        let object = info
            .as_object_mut()
            .ok_or_else(|| "session projection is not an object".to_owned())?;
        object.extend({
            let inbox = self.inbox();
            self.app()
                .executor
                .session_state_fields(inbox.store().connection(), &record.session)
        });
        object.extend(session_cost::project(
            self.app(),
            match &metrics {
                SessionMetrics::Known { accounting, .. } => accounting.as_ref(),
                SessionMetrics::ExceedsBound { .. } => None,
            },
            matches!(&metrics, SessionMetrics::Known { .. }),
        ));
        match metrics {
            SessionMetrics::Known { usage, .. } => {
                let tokens = usage.and_then(|usage| {
                    Some(json!({
                        "input": usage_float(usage.input, "input").ok()?,
                        "output": usage_float(usage.output, "output").ok()?,
                        "reasoning": usage_float(usage.reasoning, "reasoning").ok()?,
                        "cache": {
                            "read": usage_float(usage.cache_read, "cache-read-input").ok()?,
                            "write": usage_float(usage.cache_write, "cache-write-input").ok()?,
                        },
                    }))
                });
                if let Some(tokens) = tokens {
                    object.insert("tokens".to_owned(), tokens);
                }
            }
            // Accepted deviation (compat/openapi/DEVIATIONS.md, SC-HIST-01).
            SessionMetrics::ExceedsBound { .. } => {
                object.insert(
                    "metrics".to_owned(),
                    json!({
                        "state": "exceeds-bound",
                        "rows": self.app().metrics_bound.rows,
                        "bytes": self.app().metrics_bound.bytes,
                    }),
                );
            }
        }
        Ok(info)
    }
}

/// Shared row metadata; list reads deliberately do not project lifetime totals.
pub(crate) fn metadata(
    record: &grapt_session::SessionRecord,
    updated_ms: i64,
) -> Result<Value, String> {
    let mut info = json!({
        "id": record.session.as_str(),
        "projectID": record.project.as_str(),
        "time": {
            "created": record.created_ms as f64,
            "updated": updated_ms as f64,
        },
        "title": record.title,
        "location": {"directory": record.placement.directory()},
    });
    let object = info
        .as_object_mut()
        .ok_or_else(|| "session projection is not an object".to_owned())?;
    if let Some(agent) = &record.agent {
        object.insert("agent".to_owned(), json!(agent));
    }
    if let Some(model) = &record.model {
        object.insert("model".to_owned(), model.clone());
    }
    if let Some(parent) = &record.parent {
        object.insert("parentID".to_owned(), json!(parent.as_str()));
    }
    if let Some(preset) = &record.preset {
        object.insert("preset".to_owned(), json!(preset));
    }
    if let Some(workspace) = &record.workspace {
        object.insert(
            "location".to_owned(),
            json!({"directory":record.placement.directory(), "workspaceID":workspace.as_str()}),
        );
    }
    Ok(info)
}
