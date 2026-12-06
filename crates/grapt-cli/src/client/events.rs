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
        self.subscribe(&route::to(Operation::EventSubscribe, None)?, session, &[])
            .await
    }

    pub(crate) async fn events_with_auto_reply(
        &self,
        session: Option<&SessionId>,
    ) -> Result<AdvisoryStream, ApiClientError> {
        self.subscribe(
            &route::to(Operation::EventSubscribe, None)?,
            session,
            &[("x-grapt-approver-mode", "automatic".into())],
        )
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
        self.subscribe(&request, None, &[]).await
    }

    async fn subscribe(
        &self,
        request: &WireRequest,
        approver: Option<&SessionId>,
        approver_headers: &[(&'static str, String)],
    ) -> Result<AdvisoryStream, ApiClientError> {
        let headers: Vec<(&'static str, String)> = approver
            .map(|session| ("x-grapt-approver", session.as_str().to_owned()))
            .into_iter()
            .chain(approver_headers.iter().cloned())
            .collect();
        // A refusing status is refused before a byte is read, and a stream
        // of any other media type is dropped, released, unread.
        let body = match &self.backend {
            Backend::Loopback(loopback) => {
                let (head, events) = loopback.subscribe(request, &headers).await?;
                let status = super::exchange::status(head.status)?;
                if !status.is_success() {
                    return Err(ApiClientError::Status(status));
                }
                event_media(head.content_type.as_deref())?;
                EventBody::Loopback(events)
            }
            Backend::Remote(remote) => {
                let (status, content_type, body) =
                    remote.subscribe(&self.endpoint, request, &headers).await?;
                if !status.is_success() {
                    return Err(ApiClientError::Status(status));
                }
                event_media(content_type.as_deref())?;
                EventBody::Remote(body)
            }
            Backend::InProcess(local) => {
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
