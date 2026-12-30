pub(super) type Pending = (
    grapt_types::EventSeq,
    grapt_session::notice::turn_context::TurnDelta,
);

/// Effective instructions, one-shot notices, continuity resume state, and
/// preparation progress broadcast for a `ProductPlan`.
pub(super) struct InstructionContext {
    pub(super) instructions: Option<crate::instructions::EffectiveInstructions>,
    notices: Option<Vec<grapt_provider::CodexInputItem>>,
    pub(super) pending: Option<Pending>,
    pub(super) continuity_resume: Option<crate::application::stateengine_resume::ResumeContext>,
    pub(super) preparation_progress:
        tokio::sync::watch::Sender<grapt_runtime::step::ContextPreparationStage>,
}

impl InstructionContext {
    pub(super) fn new() -> Self {
        Self {
            instructions: None,
            notices: None,
            pending: None,
            continuity_resume: None,
            preparation_progress: tokio::sync::watch::channel(
                grapt_runtime::step::ContextPreparationStage::Context,
            )
            .0,
        }
    }

    pub(super) fn promoted(&mut self) {
        self.notices = None;
        self.pending = None;
    }

    // A warning discovered between tool steps belongs to the next prompt.
    pub(super) fn standing_notices(
        &mut self,
        current: &[grapt_provider::CodexInputItem],
    ) -> &[grapt_provider::CodexInputItem] {
        self.notices.get_or_insert_with(|| current.to_vec())
    }

    pub(super) fn set_continuity_resume(
        &mut self,
        resume: crate::application::stateengine_resume::ResumeContext,
    ) {
        self.continuity_resume =
            Some(resume.with_preparation_progress(self.preparation_progress.clone()));
    }

    pub(super) fn report_stage(&self, stage: grapt_runtime::step::ContextPreparationStage) {
        self.preparation_progress.send_replace(stage);
    }

    pub(super) fn subscribe_progress(
        &self,
    ) -> tokio::sync::watch::Receiver<grapt_runtime::step::ContextPreparationStage> {
        self.preparation_progress.subscribe()
    }
}
