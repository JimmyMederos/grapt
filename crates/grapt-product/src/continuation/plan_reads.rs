//! What one plan reads from a durable snapshot.
use super::*;

/// What a plan reads before anything it does can change durable history.
pub(crate) struct PlanOpening {
    /// Read before the history, so the request carries nothing past it.
    pub(crate) coverage: Option<admission::PlannedCoverage>,
    pub(crate) compaction_requested: bool,
    /// Its read failure counts only once the plan has issued its target.
    pub(crate) recovery: Result<
        Option<grapt_engine::continuation::user_input::DurableRecovery>,
        grapt_runtime::PlanRefusal,
    >,
}

impl ContinuationRead<'_, '_> {
    /// The plan's opening reads on this one snapshot. Only an execution's
    /// `first` plan answers a requested compaction.
    pub(crate) fn plan_opening(
        &self,
        first: bool,
    ) -> Result<PlanOpening, grapt_runtime::PlanRefusal> {
        use grapt_runtime::PlanRefusal;
        Ok(PlanOpening {
            coverage: self.planned_coverage().map_err(PlanRefusal::from)?,
            compaction_requested: first
                && self.compaction_requested().map_err(|failure| {
                    PlanRefusal::new(
                        format!("requested compaction is unreadable: {failure:?}"),
                        None,
                    )
                })?,
            recovery: self
                .durable_recovery()
                .map_err(|error| PlanRefusal::new(error.to_string(), None)),
        })
    }

    /// Read anchors on the same snapshot that supplied their promoted inputs.
    pub(crate) fn anchor_turns(
        &self,
        live: &request_context::turn_context::Live,
        history: &mut request_context::PlannedRecoveryContext,
    ) -> Result<
        Option<(
            grapt_types::EventSeq,
            grapt_session::notice::turn_context::TurnDelta,
        )>,
        ContextError,
    > {
        live.project(
            self.inbox.store().connection(),
            &self.continuation.session,
            history,
        )
    }

    /// The request a native-epoch route sends, and whether it replays a
    /// signature made under the leading-prefix format, which carries no epoch
    /// updates. Updates add rows and never remove a replay, so the assembly
    /// that carries them already shows one; only a replay it shows, or its
    /// refusal, needs the history without them.
    pub(crate) fn native_epoch_request(
        &self,
        prompt: &str,
        continuation_required: bool,
        updates: &[(grapt_types::EventSeq, CodexInputItem)],
    ) -> Result<(request_context::PlannedRecoveryContext, bool), ContextError> {
        let legacy = |history: &request_context::PlannedRecoveryContext| {
            history.0.iter().any(|item| {
                matches!(item, CodexInputItem::ProviderReplay(replay)
                    if replay.requires_legacy_anthropic_prefix())
            })
        };
        let current =
            self.request_with_instructions_recovery(prompt, continuation_required, updates);
        if updates.is_empty() || current.as_ref().is_ok_and(|history| !legacy(history)) {
            return current.map(|history| {
                let legacy = legacy(&history);
                (history, legacy)
            });
        }
        let plain = self.request_with_instructions_recovery(prompt, continuation_required, &[])?;
        if legacy(&plain) {
            Ok((plain, true))
        } else {
            current.map(|history| (history, false))
        }
    }
}
