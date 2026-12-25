//! One prompt preparation/admission path for foreground and background runs.
use super::{RunError, Runner};
use grapt_api::PromptResponseDto;
use grapt_types::{MessageId, SessionId};

impl Runner {
    /// Use a caller-owned key for initial admission into an exact existing Session.
    /// This does not enable replay after an uncertain transport outcome.
    pub fn with_input_id(mut self, input_id: Option<MessageId>) -> Self {
        self.input_id = input_id;
        self
    }

    /// Bound this prompt's logical provider calls at server Step admission.
    pub fn with_max_steps(mut self, maximum: Option<std::num::NonZeroU32>) -> Self {
        self.max_steps = maximum;
        self
    }

    pub(crate) fn with_max_budget_usd(mut self, limit: Option<grapt_types::UsdLimit>) -> Self {
        self.max_budget_usd = limit;
        self
    }

    pub fn with_background_timeout(
        mut self,
        limit: Option<grapt_types::BackgroundTimeout>,
    ) -> Self {
        self.background_timeout = limit;
        self
    }

    pub(crate) fn with_session_mode(mut self, mode: Option<grapt_types::SessionMode>) -> Self {
        self.session_mode = mode;
        self
    }

    pub(super) async fn configure_session(&self, session: &SessionId) -> Result<(), RunError> {
        if let Some(grapt_types::SessionMode::Plan) = self.session_mode {
            self.client
                .select_session_mode(session, grapt_types::SessionMode::Plan)
                .await?;
        }
        if let Some(preset) = self.preset {
            self.client.select_preset(session, preset).await?;
        }
        if let Some(effort) = &self.reasoning_effort {
            self.client.select_reasoning_effort(session, effort).await?;
        }
        if let Some(title) = &self.title {
            self.client.rename_session(session, title).await?;
        }
        if let Some(grapt_types::SessionMode::Implement) = self.session_mode {
            self.client
                .select_session_mode(session, grapt_types::SessionMode::Implement)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn admit_prompt(
        &self,
        session: &SessionId,
        prompt: String,
    ) -> Result<PromptResponseDto, RunError> {
        if self.resident && self.max_steps.is_some() {
            return Err(RunError::Execution(
                crate::CommandError::MaxSteps.to_string(),
            ));
        }
        self.configure_session(session).await?;
        // Non-idempotent admission is never hidden behind transport retry.
        let accepted = if self.max_budget_usd.is_some() || self.background_timeout.is_some() {
            self.client
                .prompt_with_options(
                    session,
                    prompt,
                    &self.images,
                    grapt_client::api::prompt::PromptOptions {
                        max_steps: self.max_steps,
                        max_budget_usd: self.max_budget_usd,
                        background_timeout: self.background_timeout,
                        input_id: self.input_id.as_ref(),
                    },
                )
                .await?
        } else {
            self.client
                .prompt_with_input_id(
                    session,
                    prompt,
                    &self.images,
                    self.max_steps,
                    self.input_id.as_ref(),
                )
                .await?
        };
        Ok(accepted)
    }
}
