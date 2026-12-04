//! Advisory subscription and explicit Session-scoped approval attachment.
use super::{route, AdvisoryStream, ApiClient, ApiClientError, Backend, EventBody};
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
        let body = match &self.backend {
            Backend::Http(http) => {
                let (_, url) = self.endpoint.address(request)?;
                let request = http.authorized(http.event_client.get(url));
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
                event_media(
                    response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok()),
                )?;
                EventBody::Http(response)
            }
            // A refusing status is refused before a byte is read, and a stream
            // of any other media type is dropped, released, unread.
            Backend::InProcess(local) => {
                let headers: Vec<(&'static str, String)> = approver
                    .map(|session| ("x-grapt-approver", session.as_str().to_owned()))
                    .into_iter()
                    .collect();
                let request = local.request(request, &headers, "text/event-stream");
                let events = local.subscribe(request, local.request_allowance()).await?;
                event_media(events.content_type())?;
                EventBody::Local(events)
            }
        };
        Ok(AdvisoryStream {
            body,
            buffered: Vec::new(),
            pending: VecDeque::new(),
            limits: self.limits,
            skipped_kinds: 0,
            consecutive_skips: 0,
        })
    }
}

/// Refuse an answer that is not an event stream.
fn event_media(content_type: Option<&str>) -> Result<(), ApiClientError> {
    match content_type.and_then(|value| value.split(';').next()) {
        Some("text/event-stream") => Ok(()),
        _ => Err(ApiClientError::EventContentType),
    }
}

#[cfg(test)]
mod tests;
