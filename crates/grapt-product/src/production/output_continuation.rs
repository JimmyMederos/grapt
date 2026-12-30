//! Recovery advisory; reconstructed historically without a synthetic human input.
//!
//! Copyright 2023-2026 SpaceXAI. Apache-2.0. Modified by Grapt: append only
//! for the existing Step's next request; retain consumed cues in request history.

use grapt_provider::CodexInputItem;
use grapt_runtime::OutputContinuation;

/// Once a text answer is retained, later Steps need not contain a tool
/// exchange. A newer human input clears the cue without erasing that fact.
#[derive(Default)]
pub(super) enum State {
    #[default]
    Unstarted,
    Cued(OutputContinuation),
    Retained,
}

impl State {
    pub(super) fn set(&mut self, kind: OutputContinuation) {
        match kind {
            OutputContinuation::StreamDrop => *self = Self::Retained,
            OutputContinuation::Disabled => {
                if matches!(self, Self::Cued(_)) {
                    *self = Self::Retained;
                }
            }
            kind => *self = Self::Cued(kind),
        }
    }

    pub(super) fn started(&self) -> bool {
        !matches!(self, Self::Unstarted)
    }

    pub(super) fn cue(&self) -> Option<OutputContinuation> {
        match self {
            Self::Cued(kind) => Some(*kind),
            _ => None,
        }
    }
}

pub(super) fn append(input: &mut Vec<CodexInputItem>, kind: OutputContinuation) {
    let item = match kind {
        OutputContinuation::ReasoningOnly => {
            crate::continuation::output_recovery::reasoning_only_cue_item()
        }
        _ => crate::continuation::output_recovery::cue_item(),
    };
    input.push(item);
}
