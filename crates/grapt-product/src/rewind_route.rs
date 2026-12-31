//! Conversation editing retains the event ledger and performs no file effects.

use grapt_api::wire::{
    SessionLookupApplicationError, SessionRewindApplicationError as Error,
    SessionRewindPreviewRequestDto, SessionRewindPreviewResponseDto, SessionRewindRequestDto,
    SessionRewindResponseDto, WireId,
};
use grapt_session::rewind::{self, RewindError};
use grapt_store::gateway::GatewayError;
use grapt_types::{ClockAuthority, DeterministicAuthorities, MessageId, SessionId};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::application::{context, read_projection, ServerApplication};
use crate::continuation;
use crate::questions;
use crate::wire_dto::{conflict, decode, invalid, unknown};

fn lookup(application: &ServerApplication, session: &SessionId) -> Result<(), Error> {
    context::require_session(application, session).map_err(|error| match error {
        SessionLookupApplicationError::Unavailable => Error::InvalidRequest(invalid(
            "History is temporarily unavailable; retry the request",
        )),
        SessionLookupApplicationError::SessionNotFound(value) => Error::SessionNotFound(value),
        SessionLookupApplicationError::InvalidRequest(value) => Error::InvalidRequest(value),
    })
}

fn refusal(error: RewindError) -> Error {
    let text = error.to_string();
    match error {
        RewindError::Stale | RewindError::Pending => Error::Conflict(conflict(text)),
        RewindError::NotUserPrompt
        | RewindError::AddressTooLong
        | RewindError::PromptTooLong
        | RewindError::SelectionBound
        | RewindError::MidExecution => Error::InvalidRequest(invalid(text)),
        _ => Error::Unknown(unknown(text)),
    }
}

/// A writer job that never ran is retryable; one that may have run is unknown.
fn writer_failure(error: GatewayError) -> Error {
    if error.nothing_committed() {
        Error::Conflict(conflict(format!("{error}; retry the request")))
    } else {
        Error::Unknown(unknown(format!("{error}; reload history before retrying")))
    }
}

impl ServerApplication {
    pub(crate) fn preview_rewind(
        &self,
        session_id: WireId<SessionId>,
        request: SessionRewindPreviewRequestDto,
    ) -> Result<SessionRewindPreviewResponseDto, Error> {
        let session = session_id.into_inner();
        lookup(self, &session)?;
        let value =
            serde_json::to_value(request).map_err(|error| Error::InvalidRequest(invalid(error)))?;
        let prompts = value
            .get("prompts")
            .and_then(Value::as_u64)
            .filter(|count| (1..=200).contains(count))
            .ok_or_else(|| {
                Error::InvalidRequest(invalid("Use /rewind or /rewind <1–200 earlier prompts>."))
            })?;
        let owner = session.clone();
        // A rewind preflight reads on the writer, never behind WAL readers.
        let selected = read_projection::blocking(|| {
            self.inbox_gateway().exclusive_blocking(move |inbox| {
                rewind::previous(inbox.store(), &owner, prompts as usize)
            })
        })
        .map_err(writer_failure)?
        .map_err(refusal)?;
        if selected.prompt().len() > grapt_api::wire::limits::MAX_PROMPT_TEXT_BYTES {
            return Err(Error::InvalidRequest(invalid(
                "The selected prompt exceeds the native composer limit.",
            )));
        }
        decode(json!({"data":{
            "sessionID":session.as_str(), "messageID":selected.before().as_str(),
            "tip":selected.tip().value(), "prompt":selected.prompt(),
        }}))
        .map_err(|error| Error::Unknown(unknown(error)))
    }

    pub(crate) fn commit_rewind(
        &self,
        session_id: WireId<SessionId>,
        request: SessionRewindRequestDto,
    ) -> Result<SessionRewindResponseDto, Error> {
        let session = session_id.into_inner();
        lookup(self, &session)?;
        // The same slot excludes admitted and active owners in both backends.
        // It is acquired before the inbox, and no guard crosses an await.
        let _idle = self
            .coordination
            .wake_slots
            .reserve_idle(&session)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        self.ensure_session_writer(&session)
            .map_err(|error| Error::Conflict(conflict(error)))?;
        let value =
            serde_json::to_value(request).map_err(|error| Error::InvalidRequest(invalid(error)))?;
        let before: MessageId = value
            .get("messageID")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::InvalidRequest(invalid("rewind needs a selected prompt")))?
            .parse()
            .map_err(|_| Error::InvalidRequest(invalid("rewind prompt identity is invalid")))?;
        let tip = value
            .get("tip")
            .and_then(Value::as_u64)
            .ok_or_else(|| Error::InvalidRequest(invalid("rewind needs its preview tip")))?;
        let (clock, ids) = (Arc::clone(&self.clock), Arc::clone(&self.ids));
        let (owner, selected) = (session.clone(), before.clone());
        let hub = Arc::clone(&self.hub);
        let (committed, prompt) = read_projection::blocking(|| {
            self.inbox_gateway().exclusive_blocking(move |inbox| {
                continuation::require_resolved_effects(inbox.store(), &owner)
                    .map_err(|error| Error::Conflict(conflict(error)))?;
                let selection = rewind::for_commit(
                    inbox.store(),
                    &owner,
                    &selected,
                    grapt_types::EventSeq::new(tip),
                )
                .map_err(refusal)?;
                // Validate the response vocabulary before the irreversible append.
                let _: SessionRewindPreviewResponseDto = decode(json!({"data": {
                    "sessionID":owner.as_str(), "messageID":selected.as_str(),
                    "tip":tip, "prompt":selection.prompt(),
                }}))
                .map_err(|error| Error::InvalidRequest(invalid(error)))?;
                let cut = inbox.promoted_cursor(&owner, &selected);
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                let committed = rewind::commit(
                    inbox.store_mut(),
                    &authorities,
                    &selection,
                    &mut [&mut grapt_session::instruction::InstructionProjector],
                )
                .map_err(refusal)?;
                // The conversation no longer asks these: an answer would be to
                // nothing. The rewind stands even if one cannot be withdrawn.
                let created_ms = clock.now().as_millis();
                let withdrawn = cut.map_err(Into::into).and_then(|cut| {
                    questions::withdraw_open_on(inbox, &hub, &owner, cut, created_ms)
                });
                if let Err(error) = withdrawn {
                    grapt_extensions::server_log::warn(format_args!(
                        "session {owner}: a question asked in rewound history stays open: {error}"
                    ));
                }
                Ok::<_, Error>((committed, selection.prompt().to_owned()))
            })
        })
        .map_err(writer_failure)??;
        self.clear_session_routing(&session);
        // Every subscriber must re-read rather than retaining messages removed
        // from the conversation. This advisory failure cannot undo the commit.
        self.hub
            .invalidate_session_because(&session, "conversation rewound; reload durable history");
        decode(json!({"data":{
            "sessionID":session.as_str(), "messageID":before.as_str(),
            "committedSeq":committed, "prompt":prompt,
        }}))
        .map_err(|error| Error::Unknown(unknown(error)))
    }

    /// Forget what was kept of requests whose history has just been rewritten.
    pub(crate) fn clear_session_routing(&self, session: &SessionId) {
        self.coordination.parked_shells.forget(session);
        if let Some(live) = &self.providers.snapshot().live {
            for opener in live.openers.values() {
                opener.clear_session_routing(session);
            }
        }
    }
}
