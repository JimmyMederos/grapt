//! Advisory subscription and explicit Session-scoped approval attachment.
use super::exchange::Body;
use super::{route, AdvisoryStream, ApiClient, ApiClientError, Backend};
use grapt_client_transport::contract::Operation;
use grapt_client_transport::local::LocalSubscription;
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
                let (head, events) = self
                    .open_loopback(
                        loopback,
                        request,
                        &headers,
                        "text/event-stream",
                        super::ReplyAllowance::Idle(self.event_idle),
                    )
                    .await?;
                let status = super::exchange::status(head.status)?;
                if !status.is_success() {
                    return Err(ApiClientError::Status(status));
                }
                event_media(head.content_type.as_deref())?;
                Body::Loopback(events)
            }
            Backend::Remote(remote) => {
                let (status, content_type, body) = remote
                    .subscribe(self.endpoint.locate(request)?, &headers)
                    .await
                    .map_err(ApiClientError::Transport)?;
                if !status.is_success() {
                    return Err(ApiClientError::Status(status));
                }
                event_media(content_type.as_deref())?;
                Body::Remote(body)
            }
            Backend::InProcess(local) => {
                let events = match local
                    .subscribe(request, &headers, self.request_allowance)
                    .await
                    .map_err(super::in_process::refused)?
                {
                    LocalSubscription::Opened(events) => events,
                    LocalSubscription::Refused(status) => {
                        return Err(super::in_process::status_error(status))
                    }
                };
                event_media(events.content_type())?;
                Body::Events(events)
            }
        };
        Ok(AdvisoryStream {
            body,
            framer: super::SseFramer::new(self.limits.values().sse_frame_bytes),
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
