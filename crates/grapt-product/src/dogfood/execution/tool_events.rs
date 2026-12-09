//! Retained tool rows derive from committed parent input and terminal facts.
use super::inbox_access::InboxAccessError;
use super::*;
use grapt_api::u3a::{ToolCalledData, ToolFailedData, ToolInputStartedData, ToolSuccessData};
use grapt_session::CommittedPosition;
use grapt_store::event_publication::PublicationReadError;

#[derive(Debug, thiserror::Error)]
pub(super) enum ToolPublicationError {
    #[error("tool capture belongs to another assistant")]
    WrongAssistant,
    #[error("tool input was already published")]
    AlreadyPublished,
    #[error("live parent tool bound exceeded")]
    LiveBound,
    #[error("tool opening arrived after its terminal")]
    AlreadySettled,
    #[error("tool input identity does not precede its capture")]
    CaptureOrder,
    #[error("tool identity")]
    ToolIdentity,
    #[error("tool terminal has no assistant")]
    MissingAssistant,
    #[error("tool terminal is not committed")]
    Uncommitted,
    #[error("tool event identity")]
    EventIdentity,
    #[error("progress parent id invalid")]
    ProgressParent,
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Wire(#[from] ExecutionRefusal),
    #[error("{0}")]
    Dto(&'static str),
    #[error("{0}")]
    Called(String),
    #[error("{0}")]
    Publish(#[from] grapt_api::SseError),
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Position(#[from] InboxAccessError<PublicationReadError>),
    #[error("{0}")]
    Progress(#[from] InboxAccessError<ToolReadError>),
    #[error("{0}")]
    Read(#[from] ToolReadError),
    #[error("{0}")]
    History(#[from] crate::dogfood::continuation::ToolHistoryError),
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct ToolReadError(pub(super) String);

use grapt_types::ToolCallId;

impl LiveSink {
    pub(super) fn reconcile_tool_publication(&self, error: ToolPublicationError) {
        // A legal committed result can exceed a volatile frame. Drain prior
        // valid frames and let the retained client's existing EOF/reconnect
        // hydration recover the complete result through bounded history.
        self.hub.reconcile_because(
            grapt_api::ReconcileReason::UnrepresentableFrame,
            &format!(
                "session {}: tool publication refused: {error}",
                self.session
            ),
        );
        self.publication
            .refuse(self.session.clone(), error.to_string());
    }

    pub(super) fn publish_tool_open(
        &mut self,
        captured: &CommittedPosition,
        message: &MessageId,
        call: &ToolCallId,
    ) -> Result<(), ToolPublicationError> {
        if self.message.as_ref() != Some(message) {
            return Err(ToolPublicationError::WrongAssistant);
        }
        if self.tools.contains_key(call) {
            return Err(ToolPublicationError::AlreadyPublished);
        }
        if self.tools.len() >= 128 {
            return Err(ToolPublicationError::LiveBound);
        }
        let projection = self.project_tool(call)?;
        if projection.settled {
            return Err(ToolPublicationError::AlreadySettled);
        }
        let position = self.tool_position(
            call,
            "session.tool.input.started.1",
            Some("session.tool.input.started.2"),
            "$.callID",
        )?;
        if position.seq >= captured.seq {
            return Err(ToolPublicationError::CaptureOrder);
        }
        // Track the committed parent even if advisory input publication fails.
        // Reconnect can hydrate it running; its later terminal must still settle.
        self.tools.insert(call.clone(), false);
        let data = serde_json::json!({"sessionID":self.session.as_str(),
            "assistantMessageID":message.as_str(),"callID":call.as_str(),"name":projection.name});
        let started: ToolInputStartedData = serde_json::from_value(data.clone())?;
        let called = ToolCalledData::new(
            wire_session(&self.session)?,
            wire_message(message)?,
            WireId::parse(call.as_str().to_owned()).ok_or(ToolPublicationError::ToolIdentity)?,
            &serde_json::to_string(&projection.input)?,
        )
        .map_err(ToolPublicationError::Called)?;
        self.hub.publish(&DogfoodEvent::ToolInputStarted(durable(
            &self.session,
            &position,
            started,
            false,
        )?))?;
        self.hub.publish(&DogfoodEvent::ToolCalled(durable(
            &self.session,
            captured,
            called,
            false,
        )?))?;
        Ok(())
    }

    pub(super) fn publish_tool_terminal(
        &mut self,
        call: &ToolCallId,
    ) -> Result<(), ToolPublicationError> {
        // Private nested calls never created model/UI tool content. Duplicate
        // callbacks cannot overwrite a settled row or resurrect progress.
        if self.tools.get(call) != Some(&false) {
            return Ok(());
        }
        let message = self
            .message
            .as_ref()
            .ok_or(ToolPublicationError::MissingAssistant)?;
        let projection = self.project_tool(call)?;
        if !projection.settled {
            return Err(ToolPublicationError::Uncommitted);
        }
        let raw = crate::dogfood::history_json::tool_state_json(&projection, &self.artifacts, true)
            .map_err(ToolReadError)?;
        let session = wire_session(&self.session)?;
        let message = wire_message(message)?;
        let identity =
            WireId::parse(call.as_str().to_owned()).ok_or(ToolPublicationError::ToolIdentity)?;
        let position = self.tool_position(call, "session.tool.terminal.1", None, "$.call")?;
        let event = if projection.error.is_some() {
            let state = serde_json::from_str(&raw)?;
            let failed = ToolFailedData::from_history(session, message, identity, state)
                .map_err(ToolPublicationError::Dto)?;
            DogfoodEvent::ToolFailed(durable(&self.session, &position, failed, true)?)
        } else {
            let state = serde_json::from_str(&raw)?;
            let success = ToolSuccessData::from_history(session, message, identity, state)
                .map_err(ToolPublicationError::Dto)?;
            DogfoodEvent::ToolSuccess(durable(&self.session, &position, success, true)?)
        };
        self.hub.publish(&event)?;
        self.tools.insert(call.clone(), true);
        Ok(())
    }

    fn project_tool(
        &self,
        call: &ToolCallId,
    ) -> Result<crate::dogfood::continuation::ToolProjection, ToolPublicationError> {
        let gateway = self.access.gateway();
        let artifacts = self.artifacts.clone();
        let session = self.session.clone();
        let call = call.clone();
        crate::dogfood::read_projection::blocking(|| {
            gateway.exclusive_blocking(move |inbox| {
                crate::dogfood::continuation::project_tool(
                    inbox.store(),
                    &artifacts,
                    &session,
                    &call,
                )
            })
        })?
        .map_err(ToolPublicationError::History)
    }

    fn tool_position(
        &self,
        call: &ToolCallId,
        kind: &str,
        second_kind: Option<&str>,
        path: &str,
    ) -> Result<CommittedPosition, ToolPublicationError> {
        let (session, call) = (self.session.clone(), call.clone());
        let (kind, second_kind, path) = (
            kind.to_owned(),
            second_kind.map(str::to_owned),
            path.to_owned(),
        );
        let position = self.access.read_blocking(move |inbox| {
            grapt_store::event_publication::tool_position(
                inbox.store(),
                &session,
                &call,
                &kind,
                second_kind.as_deref(),
                &path,
            )
        })?;
        Ok(CommittedPosition {
            event: position.event,
            seq: position.seq,
            created_ms: position.created_ms,
        })
    }
}

fn durable<D>(
    session: &SessionId,
    position: &CommittedPosition,
    data: D,
    terminal: bool,
) -> Result<DurableEvent<D>, ToolPublicationError> {
    let aggregate = AggregateIdDto::try_new(session.as_str()).map_err(ToolPublicationError::Dto)?;
    let reference = if terminal {
        DurableEventRef::tool_terminal(aggregate, position.seq.into())
    } else {
        DurableEventRef::new(aggregate, position.seq.into())
    };
    Ok(DurableEvent::new(
        WireId::parse(position.event.as_str().to_owned())
            .ok_or(ToolPublicationError::EventIdentity)?,
        FiniteF64::try_new(position.created_ms as f64).map_err(ToolPublicationError::Dto)?,
        reference,
        data,
    ))
}
