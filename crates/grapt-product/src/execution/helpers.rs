use super::*;

#[derive(Debug, thiserror::Error)]
pub(crate) enum InputReadError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("promoted input text is unavailable: {0}")]
    Promoted(#[source] grapt_session::inbox::InboxError),
    #[error("promoted input metadata is invalid: {0}")]
    InvalidMetadata(&'static str),
    #[error("last Step unreadable: {0}")]
    LastStep(#[source] rusqlite::Error),
    #[error("next Step identity was refused")]
    StepIdentity,
}

pub(super) async fn promoted_turn(
    gateway: &InboxGateway,
    session: &SessionId,
    promotion: &Promotion,
) -> Result<
    (
        String,
        Option<MessageId>,
        Option<grapt_types::BackgroundTimeout>,
    ),
    InputReadError,
> {
    let session = session.clone();
    let input = promotion.input.message().clone();
    let (promoted, approval_owner) = gateway
        .exclusive(move |inbox| {
            let promoted = inbox.promoted_input(&session, &input)?;
            let approval_owner = inbox.approval_owner_input(&session, &input)?;
            Ok((promoted, approval_owner))
        })
        .await?
        .map_err(InputReadError::Promoted)?;
    let background_timeout =
        grapt_session::inbox::admission::options::background_timeout(promoted.metadata.as_ref())
            .map_err(InputReadError::InvalidMetadata)?;
    Ok((promoted.text, approval_owner, background_timeout))
}

pub(crate) async fn next_step(
    gateway: &InboxGateway,
    session: &SessionId,
) -> Result<StepNumber, InputReadError> {
    let session = session.clone();
    gateway
        .exclusive(move |inbox| next_step_on(inbox.store(), &session))
        .await?
}

fn next_step_on(
    store: &grapt_store::EventStore,
    session: &SessionId,
) -> Result<StepNumber, InputReadError> {
    let last: i64 = store.connection()
        .query_row(
            "SELECT COALESCE(MAX(CAST(json_extract(data, '$.step') AS INTEGER)), 0) \
             FROM event WHERE aggregate_id = ?1 \
               AND type IN ('session.step.ended.2', 'session.step.failed.2', 'session.step.ended.3', 'session.step.failed.3')",
            [session.as_str()],
            |row| row.get(0),
        )
        .map_err(InputReadError::LastStep)?;
    last.checked_add(1)
        .and_then(|value| u32::try_from(value).ok())
        .and_then(StepNumber::new)
        .ok_or(InputReadError::StepIdentity)
}

pub(super) fn dto_string(value: &str) -> Result<grapt_api::wire::DtoString, ExecutionRefusal> {
    grapt_api::wire::DtoString::try_new(value.to_owned())
        .map_err(|error| ExecutionRefusal::Run(error.to_owned()))
}

pub(super) fn finite(value: i64) -> Result<FiniteF64, ExecutionRefusal> {
    FiniteF64::try_new(value as f64).map_err(|error| ExecutionRefusal::Run(error.to_owned()))
}

pub(super) fn wire_event(event: &EventId) -> Result<WireId<EventId>, ExecutionRefusal> {
    WireId::parse(event.as_str().to_owned())
        .ok_or_else(|| ExecutionRefusal::Run("wire event identity was invalid".to_owned()))
}

pub(super) fn wire_session(session: &SessionId) -> Result<WireId<SessionId>, ExecutionRefusal> {
    WireId::parse(session.as_str().to_owned())
        .ok_or_else(|| ExecutionRefusal::Run("wire session identity was invalid".to_owned()))
}

pub(super) fn wire_message(message: &MessageId) -> Result<WireId<MessageId>, ExecutionRefusal> {
    WireId::parse(message.as_str().to_owned())
        .ok_or_else(|| ExecutionRefusal::Run("wire message identity was invalid".to_owned()))
}

pub(super) fn durable_ref(
    session: &SessionId,
    seq: u64,
) -> Result<DurableEventRef, ExecutionRefusal> {
    let aggregate = AggregateIdDto::try_new(session.as_str().to_owned())
        .map_err(|error| ExecutionRefusal::Run(error.to_owned()))?;
    Ok(DurableEventRef::new(aggregate, seq.into()))
}

pub(super) fn block_started(
    position: &grapt_session::CommittedPosition,
    fact: &grapt_store::event::session_message::ContentBlockOpenedFact,
    session: &SessionId,
    ordinal: u64,
) -> Result<DogfoodEvent, ExecutionRefusal> {
    use grapt_engine::execution::block_events::{self, BlockKind};
    let projected = block_events::started(position, fact, session, ordinal);
    let event = DurableEvent::new(
        wire_event(&projected.position.event)?,
        finite(projected.position.created_ms)?,
        durable_ref(projected.session, projected.position.seq)?,
        SliceStartedData::new(
            wire_session(projected.session)?,
            wire_message(projected.message)?,
            projected.ordinal.into(),
        ),
    );
    Ok(match projected.kind {
        BlockKind::Text => DogfoodEvent::TextStarted(event),
        BlockKind::Reasoning => DogfoodEvent::ReasoningStarted(event),
    })
}

pub(super) fn block_ended(
    position: &grapt_session::CommittedPosition,
    fact: &grapt_store::event::session_message::ContentAppendedFact,
    session: &SessionId,
    block: &LiveBlock,
) -> Result<DogfoodEvent, ExecutionRefusal> {
    let projected = grapt_engine::execution::block_events::ended(position, fact, session, block)
        .map_err(|error| ExecutionRefusal::Run(error.to_string()))?;
    wire_block_ended(projected)
}

pub(super) fn block_ended_elided(
    position: &grapt_session::CommittedPosition,
    fact: &grapt_store::event::session_message::ContentAppendedFact,
    session: &SessionId,
    block: &LiveBlock,
) -> Result<DogfoodEvent, ExecutionRefusal> {
    let projected =
        grapt_engine::execution::block_events::ended_elided(position, fact, session, block)
            .map_err(|error| ExecutionRefusal::Run(error.to_string()))?;
    wire_block_ended(projected)
}

fn wire_block_ended(
    projected: grapt_engine::execution::block_events::EndedBlock<'_>,
) -> Result<DogfoodEvent, ExecutionRefusal> {
    use grapt_engine::execution::block_events::{BlockKind, EndedBlockText};
    let data = match projected.text {
        EndedBlockText::Complete(text) => SliceEndedData::new(
            wire_session(projected.session)?,
            wire_message(projected.message)?,
            projected.ordinal.into(),
            dto_string(text)?,
        ),
        EndedBlockText::Elided {
            text_bytes,
            text_sha256,
        } => SliceEndedData::elided(
            wire_session(projected.session)?,
            wire_message(projected.message)?,
            projected.ordinal.into(),
            text_bytes.into(),
            dto_string(&text_sha256)?,
        ),
    };
    let event = DurableEvent::new(
        wire_event(&projected.position.event)?,
        finite(projected.position.created_ms)?,
        durable_ref(projected.session, projected.position.seq)?,
        data,
    );
    Ok(match projected.kind {
        BlockKind::Text => DogfoodEvent::TextEnded(event),
        BlockKind::Reasoning => DogfoodEvent::ReasoningEnded(event),
    })
}

#[cfg(test)]
mod block_event_wire_tests {
    use super::*;
    use grapt_session::CommittedPosition;
    use grapt_store::event::session_message::{
        ContentAppendedFact, ContentBlockKind, ContentBlockOpenedFact,
    };
    use grapt_types::{
        ArtifactDigest, ArtifactId, ArtifactRef, CaptureDisposition, ContentOrdinal,
        NormalizedContentItem,
    };

    fn ended_frames(text: &str) -> Result<(String, String), Box<dyn std::error::Error>> {
        let session: SessionId = "ses_block_elision".parse()?;
        let message: MessageId = "msg_block_elision".parse()?;
        let attempt = PhysicalAttemptId::new("pat_block_elision").ok_or("attempt")?;
        let opening =
            ContentBlockOpenedFact::new(attempt, message.clone(), 7, ContentBlockKind::Text);
        let position = CommittedPosition {
            event: "evt_block_elision_open".parse()?,
            seq: 4,
            created_ms: 123,
        };
        let captured = ContentAppendedFact::new(
            message,
            NormalizedContentItem::new(
                ContentOrdinal::new(3),
                ContentKind::Text,
                ArtifactRef::new(
                    ArtifactId::new("art_block_elision").ok_or("artifact")?,
                    text.len() as u64,
                    ArtifactDigest::new("sha256:block").ok_or("digest")?,
                ),
            ),
            CaptureDisposition::Complete,
        )?;
        let ended_position = CommittedPosition {
            event: "evt_block_elision_content".parse()?,
            seq: 5,
            created_ms: 456,
        };
        let block = LiveBlock {
            block: 7,
            kind: ContentKind::Text,
            opening,
            position: position.clone(),
            text: text.into(),
            public: Some((position.seq, 0)),
        };
        Ok((
            serde_json::to_string(&block_ended(&ended_position, &captured, &session, &block)?)?,
            serde_json::to_string(&block_ended_elided(
                &ended_position,
                &captured,
                &session,
                &block,
            )?)?,
        ))
    }

    #[test]
    fn an_ended_frame_that_fits_is_byte_identical_to_the_frozen_shape(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (whole, _) = ended_frames("hello")?;
        assert_eq!(
            whole,
            concat!(
                r#"{"type":"session.text.ended","id":"evt_block_elision_content","created":456.0,"#,
                r#""durable":{"aggregateID":"ses_block_elision","seq":5,"version":1},"#,
                r#""data":{"sessionID":"ses_block_elision","assistantMessageID":"msg_block_elision","#,
                r#""ordinal":0,"text":"hello"}}"#
            )
        );
        Ok(())
    }

    #[test]
    fn an_elided_ended_frame_carries_the_length_and_digest_of_the_raw_text(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (_, elided) = ended_frames("hello")?;
        let value: serde_json::Value = serde_json::from_str(&elided)?;
        assert_eq!(value["type"], "session.text.ended");
        assert_eq!(
            value["data"],
            serde_json::json!({
                "sessionID": "ses_block_elision",
                "assistantMessageID": "msg_block_elision",
                "ordinal": 0,
                "text": "",
                "textBytes": 5,
                "textSha256": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
            })
        );
        let (_, elided) = ended_frames("é\u{1}")?;
        let value: serde_json::Value = serde_json::from_str(&elided)?;
        assert_eq!(value["data"]["textBytes"], 3);
        Ok(())
    }
}
