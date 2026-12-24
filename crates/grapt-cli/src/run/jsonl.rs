//! Snapshot once, then publish completed message upserts from durable pages.
//!
//! Completion-based JSONL publication.
//! Modified for Grapt's bounded durable reads and typed IDs.
//! Copyright 2025 OpenAI, Apache-2.0; license and NOTICE retained in licenses/openai-codex/.

use std::{collections::BTreeMap, io::Write};

use grapt_api::{
    wire::{
        SessionMessageAssistantDtoContentItem as AssistantContent,
        SessionMessageCompactionDto as Compaction, SessionMessageInfoDto as Message,
    },
    SessionMessagesResponseDto,
};
use grapt_types::{MessageId, SessionId};
use serde::Serialize;

use super::{helpers::HelperUsage, RunError};
use crate::{ApiClient, ApiClientError, BoundedOutput};

#[derive(Default)]
pub(super) struct JsonlMessages {
    initialized: bool,
    // Only emitted values belonging to the current bounded page are retained.
    emitted: BTreeMap<MessageId, Vec<u8>>,
    helpers: HelperUsage,
    /// Only a turn that called a tool can have a helper.
    called_tool: bool,
    helpers_unread: bool,
}

#[derive(Serialize)]
struct Updates<'a> {
    r#type: &'static str,
    #[serde(
        rename = "sessionID",
        serialize_with = "super::outcome::serialize_session"
    )]
    session: &'a SessionId,
    data: Vec<&'a Message>,
}

impl JsonlMessages {
    /// Count helper usage from a prompt admitted at this service time.
    pub(super) fn begin(&mut self, admitted: f64) {
        self.helpers.begin(admitted);
    }

    /// Emit `page`'s new rows. Helper usage precedes the rows that follow from
    /// it, so the run's own answer stays last; only the first record, which is
    /// a whole history page, precedes everything.
    pub(super) async fn publish<O: Write, E: Write>(
        &mut self,
        client: &ApiClient,
        session: &SessionId,
        page: &SessionMessagesResponseDto,
        terminal: bool,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<(), RunError> {
        let answered = self.answered(page);
        if !self.initialized {
            self.emit(session, page, terminal, output)?;
        }
        if self.called_tool && (terminal || answered) {
            let unread = self.helpers.unread(client, session).await;
            for (helper, rows) in &unread.rows {
                output.machine(&Updates {
                    r#type: "session.messages.upsert",
                    session: helper,
                    data: rows.iter().collect(),
                })?;
            }
            // Usage is a report about the run, never its outcome.
            if let Some(error) = unread.failure.filter(|_| !self.helpers_unread) {
                self.helpers_unread = true;
                output.diagnostic(&format!(
                    "helper usage could not be read; this run's usage may be incomplete: {error}"
                ))?;
            }
        }
        self.emit(session, page, terminal, output)
    }

    /// Whether `page` completes a step not emitted yet.
    fn answered(&mut self, page: &SessionMessagesResponseDto) -> bool {
        let mut answered = false;
        for row in page.data().get().as_slice() {
            if let Message::Assistant(step) = row {
                self.called_tool |= step
                    .content()
                    .get()
                    .as_slice()
                    .iter()
                    .any(|item| matches!(item, AssistantContent::Tool(_)));
                answered |= complete(row) && !self.emitted.contains_key(id(row));
            }
        }
        answered
    }

    /// Seed already-completed history from an initial attach snapshot so later
    /// calls emit only new updates without replaying prior messages.
    pub(super) fn seed(&mut self, page: &SessionMessagesResponseDto) -> Result<(), RunError> {
        let mut emitted = BTreeMap::new();
        for row in page.data().get().as_slice() {
            if complete(row) {
                let encoded = serde_json::to_vec(row).map_err(|_| ApiClientError::Encode)?;
                emitted.insert(id(row).clone(), encoded);
            }
        }
        self.initialized = true;
        self.emitted = emitted;
        Ok(())
    }

    fn emit<O: Write, E: Write>(
        &mut self,
        session: &SessionId,
        page: &SessionMessagesResponseDto,
        terminal: bool,
        output: &mut BoundedOutput<O, E>,
    ) -> Result<(), RunError> {
        let mut next = BTreeMap::new();
        let mut updates = Vec::new();
        for row in page.data().get().as_slice() {
            let id = id(row);
            let previous = self.emitted.remove(id);
            if !self.initialized || terminal || complete(row) {
                let encoded = serde_json::to_vec(row).map_err(|_| ApiClientError::Encode)?;
                if previous.as_ref() != Some(&encoded) {
                    updates.push(row);
                }
                next.insert(id.clone(), encoded);
            } else if let Some(previous) = previous {
                next.insert(id.clone(), previous);
            }
        }
        if !self.initialized {
            output.machine(page)?;
        } else if !updates.is_empty() {
            output.machine(&Updates {
                r#type: "session.messages.upsert",
                session,
                data: updates,
            })?;
        }
        self.initialized = true;
        self.emitted = next;
        Ok(())
    }
}

fn complete(row: &Message) -> bool {
    match row {
        Message::Assistant(row) => row.time().get().completed().as_present().is_some(),
        Message::Shell(row) => row.time().get().completed().as_present().is_some(),
        Message::Compaction(row) => !matches!(row.as_ref(), Compaction::Running(_)),
        _ => true,
    }
}

fn id(row: &Message) -> &MessageId {
    match row {
        Message::AgentSelected(row) => row.id().get().as_inner(),
        Message::ModelSelected(row) => row.id().get().as_inner(),
        Message::User(row) => row.id().get().as_inner(),
        Message::Synthetic(row) => row.id().get().as_inner(),
        Message::System(row) => row.id().get().as_inner(),
        Message::Skill(row) => row.id().get().as_inner(),
        Message::Shell(row) => row.id().get().as_inner(),
        Message::Assistant(row) => row.id().get().as_inner(),
        Message::Compaction(row) => match row.as_ref() {
            Compaction::Running(row) => row.id().get().as_inner(),
            Compaction::Completed(row) => row.id().get().as_inner(),
            Compaction::Failed(row) => row.id().get().as_inner(),
        },
    }
}
