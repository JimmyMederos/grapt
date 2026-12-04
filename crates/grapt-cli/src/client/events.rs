//! Advisory subscription and explicit Session-scoped approval attachment.
use super::{route, AdvisoryStream, ApiClient, ApiClientError};
use grapt_client_transport::contract::Operation;
use grapt_client_transport::transport::WireRequest;
use grapt_types::SessionId;
use std::collections::VecDeque;

impl ApiClient {
    pub async fn events(&self) -> Result<AdvisoryStream, ApiClientError> {
        self.events_with_approver(None).await
    }

    pub async fn events_with_approver(
        &self,
        session: Option<&SessionId>,
    ) -> Result<AdvisoryStream, ApiClientError> {
        self.subscribe(&route::to(Operation::EventSubscribe, None)?, session)
            .await
    }

    /// Hold a window on `session` for as long as the returned stream lives:
    /// once its last window is gone, the service stops what still runs there.
    pub async fn session_window(
        &self,
        session: &SessionId,
    ) -> Result<AdvisoryStream, ApiClientError> {
        let request =
            route::to(Operation::EventSubscribe, None)?.with_query("session", session.as_str());
        self.subscribe(&request, None).await
    }

    async fn subscribe(
        &self,
        request: &WireRequest,
        approver: Option<&SessionId>,
    ) -> Result<AdvisoryStream, ApiClientError> {
        let (_, url) = self.endpoint.address(request)?;
        let request = self.authorized(self.event_client.get(url));
        let request = match approver {
            Some(session) => request.header("x-grapt-approver", session.as_str()),
            None => request,
        };
        let response = request
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send()
            .await
            .map_err(ApiClientError::Transport)?;
        if !response.status().is_success() {
            return Err(ApiClientError::Status(response.status()));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next());
        if content_type != Some("text/event-stream") {
            return Err(ApiClientError::EventContentType);
        }
        Ok(AdvisoryStream {
            response,
            buffered: Vec::new(),
            pending: VecDeque::new(),
            limits: self.limits,
            skipped_kinds: 0,
            consecutive_skips: 0,
        })
    }
}

#[cfg(test)]
mod tests;
