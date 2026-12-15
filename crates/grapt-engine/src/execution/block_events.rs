//! Pure compatibility projection of facts delivered by the committing owner.
//! No lookup by normalized block number, byte length, or newest Session row.

use grapt_session::CommittedPosition;
use grapt_store::event::session_message::{
    ContentAppendedFact, ContentBlockKind, ContentBlockOpenedFact,
};
use grapt_types::{CaptureDisposition, ContentKind, MessageId, SessionId};

#[derive(Debug)]
pub struct LiveBlock {
    pub block: u32,
    pub opening: ContentBlockOpenedFact,
    pub position: CommittedPosition,
    pub kind: ContentKind,
    pub text: String,
    // Set on first nonempty delta: empty blocks never consume a transcript row.
    pub public: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Text,
    Reasoning,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StartedBlock<'a> {
    pub position: &'a CommittedPosition,
    pub session: &'a SessionId,
    pub message: &'a MessageId,
    pub ordinal: u64,
    pub kind: BlockKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EndedBlockText<'a> {
    Complete(&'a str),
    Elided {
        text_bytes: u64,
        text_sha256: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct EndedBlock<'a> {
    pub position: &'a CommittedPosition,
    pub session: &'a SessionId,
    pub message: &'a MessageId,
    pub ordinal: u64,
    pub kind: BlockKind,
    pub text: EndedBlockText<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BlockEventError {
    #[error("block was never published")]
    Unpublished,
    #[error("committed capture disagrees with public content; hydration required")]
    CaptureDisagreement,
    #[error("unsupported streaming kind")]
    UnsupportedKind,
}

pub fn started<'a>(
    position: &'a CommittedPosition,
    fact: &'a ContentBlockOpenedFact,
    session: &'a SessionId,
    ordinal: u64,
) -> StartedBlock<'a> {
    let kind = match fact.kind() {
        ContentBlockKind::Text => BlockKind::Text,
        ContentBlockKind::Reasoning => BlockKind::Reasoning,
    };
    StartedBlock {
        position,
        session,
        message: fact.message(),
        ordinal,
        kind,
    }
}

pub fn ended<'a>(
    position: &'a CommittedPosition,
    fact: &'a ContentAppendedFact,
    session: &'a SessionId,
    block: &'a LiveBlock,
) -> Result<EndedBlock<'a>, BlockEventError> {
    ended_as(position, fact, session, block, || {
        EndedBlockText::Complete(&block.text)
    })
}

/// [`ended`] for a block whose whole text would not fit the live event
/// bound: the frame carries the text's length and SHA-256 instead, which a
/// client checks against the deltas it already holds.
pub fn ended_elided<'a>(
    position: &'a CommittedPosition,
    fact: &'a ContentAppendedFact,
    session: &'a SessionId,
    block: &'a LiveBlock,
) -> Result<EndedBlock<'a>, BlockEventError> {
    ended_as(position, fact, session, block, || EndedBlockText::Elided {
        text_bytes: block.text.len() as u64,
        text_sha256: sha256(block.text.as_bytes()),
    })
}

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn ended_as<'a>(
    position: &'a CommittedPosition,
    fact: &'a ContentAppendedFact,
    session: &'a SessionId,
    block: &'a LiveBlock,
    text: impl FnOnce() -> EndedBlockText<'a>,
) -> Result<EndedBlock<'a>, BlockEventError> {
    let (_, ordinal) = block.public.ok_or(BlockEventError::Unpublished)?;
    if fact.message() != block.opening.message()
        || fact.item().kind() != &block.kind
        || fact.item().payload().length() != block.text.len() as u64
        || fact.disposition() != CaptureDisposition::Complete
    {
        return Err(BlockEventError::CaptureDisagreement);
    }
    let kind = match block.kind {
        ContentKind::Text => BlockKind::Text,
        ContentKind::Reasoning => BlockKind::Reasoning,
        _ => return Err(BlockEventError::UnsupportedKind),
    };
    Ok(EndedBlock {
        position,
        session,
        message: fact.message(),
        ordinal,
        kind,
        text: text(),
    })
}

#[cfg(test)]
mod tests {
    use grapt_types::{
        ArtifactDigest, ArtifactId, ArtifactRef, ContentOrdinal, NormalizedContentItem,
        PhysicalAttemptId,
    };

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn equal_length_reused_blocks_keep_distinct_coordinates_and_reject_mismatches() -> TestResult {
        let session: SessionId = "ses_block_projection".parse()?;
        let message: MessageId = "msg_block_projection".parse()?;
        let attempt = PhysicalAttemptId::new("pat_block_projection").ok_or("attempt")?;
        let opening =
            ContentBlockOpenedFact::new(attempt, message.clone(), 7, ContentBlockKind::Text);
        for ordinal in [0_u64, 1] {
            let position = CommittedPosition {
                event: format!("evt_block_open_{ordinal}").parse()?,
                seq: ordinal * 2,
                created_ms: 123,
            };
            let opened = started(&position, &opening, &session, ordinal);
            assert_eq!(opened.position.event, position.event);
            assert_eq!(opened.position.seq, position.seq);
            assert_eq!(opened.ordinal, ordinal);
            assert_eq!(opened.kind, BlockKind::Text);

            let reference = ArtifactRef::new(
                ArtifactId::new(format!("art_block_{ordinal}")).ok_or("artifact")?,
                5,
                ArtifactDigest::new("sha256:block").ok_or("digest")?,
            );
            let captured = ContentAppendedFact::new(
                message.clone(),
                NormalizedContentItem::new(
                    ContentOrdinal::new(ordinal + 3),
                    ContentKind::Text,
                    reference,
                ),
                CaptureDisposition::Complete,
            )?;
            let ended_position = CommittedPosition {
                event: format!("evt_block_content_{ordinal}").parse()?,
                seq: position.seq + 1,
                created_ms: 456,
            };
            let block = LiveBlock {
                block: 7,
                kind: ContentKind::Text,
                opening: opening.clone(),
                position: position.clone(),
                text: "hello".into(),
                public: Some((position.seq, ordinal)),
            };
            let projected = ended(&ended_position, &captured, &session, &block)?;
            assert_eq!(projected.position.event, ended_position.event);
            assert_eq!(projected.ordinal, ordinal);
            assert_eq!(projected.text, EndedBlockText::Complete("hello"));

            let incomplete = LiveBlock {
                text: "shortened public value".into(),
                ..block
            };
            assert_eq!(
                ended(&ended_position, &captured, &session, &incomplete),
                Err(BlockEventError::CaptureDisagreement)
            );
        }
        Ok(())
    }

    #[test]
    fn elided_projection_carries_byte_length_and_sha256() -> TestResult {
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
        let ended_position = CommittedPosition {
            event: "evt_block_elision_content".parse()?,
            seq: 5,
            created_ms: 456,
        };
        for (text, expected_bytes, expected_sha) in [
            (
                "hello",
                5,
                "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
            ),
            (
                "é\u{1}",
                3,
                "03a2646914c40baa00d3fbccbda0d9183251edeb4050253d9af8cd4a828f9d42",
            ),
        ] {
            let captured = ContentAppendedFact::new(
                message.clone(),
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
            let block = LiveBlock {
                block: 7,
                kind: ContentKind::Text,
                opening: opening.clone(),
                position: position.clone(),
                text: text.into(),
                public: Some((position.seq, 0)),
            };
            let elided = ended_elided(&ended_position, &captured, &session, &block)?;
            assert_eq!(
                elided.text,
                EndedBlockText::Elided {
                    text_bytes: expected_bytes,
                    text_sha256: expected_sha.to_owned(),
                }
            );
        }
        Ok(())
    }
}
