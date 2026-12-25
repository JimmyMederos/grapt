//! One non-idempotent prompt admission, including explicit prepared images.
use super::route;
use super::{bounded_body, json_response, ApiClient, ApiClientError, MAX_RESPONSE_BODY_BYTES};
use crate::contract::{Operation, SessionOperation};
use grapt_api::wire::PromptInputFileAttachmentDto;
use grapt_api::{PromptRequestDto, PromptResponseDto, PromptText, WireId};
use grapt_schema::{Optional, OptionalNullable, Required};
use grapt_types::SessionId;

#[derive(Debug)]
pub struct PromptOptions<'a> {
    pub max_steps: Option<std::num::NonZeroU32>,
    pub max_budget_usd: Option<grapt_types::UsdLimit>,
    pub background_timeout: Option<grapt_types::BackgroundTimeout>,
    pub input_id: Option<&'a grapt_types::MessageId>,
}

impl ApiClient {
    pub async fn prompt(
        &self,
        session: &SessionId,
        text: String,
    ) -> Result<PromptResponseDto, ApiClientError> {
        let text = PromptText::try_new(text).map_err(|_| ApiClientError::PromptBound)?;
        let body = PromptRequestDto::new(
            OptionalNullable::absent(),
            Required::new(text),
            Optional::absent(),
            Optional::absent(),
            Optional::absent(),
            OptionalNullable::absent(),
            OptionalNullable::absent(),
        );
        self.send_wire(&route::json(
            route::to(Operation::Session(SessionOperation::Prompt), Some(session))?,
            &body,
        )?)
        .await
    }

    /// Submit once with an optional caller-owned identity. Transport uncertainty
    /// is returned to the caller, never resolved by automatically replaying input.
    pub async fn prompt_with_input_id(
        &self,
        session: &SessionId,
        text: String,
        files: &[PromptInputFileAttachmentDto],
        maximum: Option<std::num::NonZeroU32>,
        input_id: Option<&grapt_types::MessageId>,
    ) -> Result<PromptResponseDto, ApiClientError> {
        self.prompt_with_options(
            session,
            text,
            files,
            PromptOptions {
                max_steps: maximum,
                max_budget_usd: None,
                background_timeout: None,
                input_id,
            },
        )
        .await
    }

    pub async fn prompt_with_options(
        &self,
        session: &SessionId,
        text: String,
        files: &[PromptInputFileAttachmentDto],
        options: PromptOptions<'_>,
    ) -> Result<PromptResponseDto, ApiClientError> {
        let PromptOptions {
            max_steps,
            max_budget_usd,
            background_timeout,
            input_id,
        } = options;
        if files.is_empty()
            && max_steps.is_none()
            && max_budget_usd.is_none()
            && background_timeout.is_none()
            && input_id.is_none()
        {
            return self.prompt(session, text).await;
        }
        if files.len() > 4 {
            return Err(ApiClientError::PromptBound);
        }
        let mut body = serde_json::json!({"text":text});
        if let Some(input_id) = input_id {
            body["id"] = serde_json::json!(input_id.as_str());
            body["delivery"] = serde_json::json!("queue");
            body["metadata"] = serde_json::json!({"origin":"seat-startup"});
        }
        if !files.is_empty() {
            body["files"] = serde_json::json!(files);
        }
        if let Some(maximum) = max_steps {
            body["metadata"]["maxSteps"] = serde_json::json!(maximum.get());
        }
        if let Some(limit) = max_budget_usd {
            body["maxBudgetUsd"] = serde_json::json!(limit.amount().amount());
        }
        if let Some(limit) = background_timeout {
            body["metadata"]["backgroundTimeoutMs"] = serde_json::json!(limit.as_ms());
        }
        let bytes = serde_json::to_vec(&body).map_err(|_| ApiClientError::Encode)?;
        grapt_api::wire::decode_image_prompt(&bytes).map_err(|_| ApiClientError::PromptBound)?;
        let response = self
            .exchange(
                &route::to(Operation::Session(SessionOperation::Prompt), Some(session))?
                    .with_body(bytes),
            )
            .send()
            .await?;
        let response = json_response(response).await?;
        let bytes = bounded_body(response, MAX_RESPONSE_BODY_BYTES).await?;
        let accepted: PromptResponseDto =
            serde_json::from_slice(&bytes).map_err(|_| ApiClientError::Decode)?;
        if let Some(id) = input_id {
            // The answer must echo the input and Session this prompt named,
            // compared as typed wire identities.
            let echoed = WireId::parse(id.as_str().to_owned());
            let session = WireId::parse(session.to_string());
            if echoed.as_ref() != Some(accepted.data().get().id().get())
                || session.as_ref() != Some(accepted.data().get().session_id().get())
            {
                return Err(ApiClientError::Decode);
            }
        }
        Ok(accepted)
    }
}
