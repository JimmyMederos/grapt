//! A live delta as a subscriber that opted into positions receives it.
use serde::Serialize;

use super::{DogfoodEvent, FiniteF64, SliceDeltaData, WireId};
use crate::wire::dto::NonNegativeU64;

impl DogfoodEvent {
    /// A live delta as a positions subscriber receives it; `None` for every
    /// other kind, which a positions subscriber receives unchanged.
    pub(in crate::wire) fn positioned_delta(&self, from: u64) -> Option<PositionedDelta<'_>> {
        match self {
            Self::TextDelta(event) | Self::ReasoningDelta(event) => Some(PositionedDelta {
                kind: self.kind(),
                id: &event.id,
                created: &event.created,
                data: SliceDeltaPositionedData {
                    delta: &event.data,
                    from: from.into(),
                },
            }),
            _ => None,
        }
    }
}

/// A delta's fields plus `from`: the block's UTF-8 byte offset before it.
/// Sent only to subscribers that opted into positions; `SliceDeltaData` and
/// every legacy frame are unchanged.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SliceDeltaPositionedData<'a> {
    #[serde(flatten)]
    delta: &'a SliceDeltaData,
    from: NonNegativeU64,
}

/// The live envelope, field for field, around a positioned delta.
#[derive(Debug, Serialize)]
pub(in crate::wire) struct PositionedDelta<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a WireId<grapt_types::EventId>,
    created: &'a FiniteF64,
    data: SliceDeltaPositionedData<'a>,
}
