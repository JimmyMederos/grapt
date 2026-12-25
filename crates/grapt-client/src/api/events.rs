//! An event stream opened under the client's credential, refused before a
//! byte is read when its status refuses or its media type is not an event
//! stream.
use super::exchange::Body;
use super::{ApiClient, ApiClientError, Backend};
use crate::local::LocalSubscription;
use crate::transport::WireRequest;
use grapt_types::SessionId;

/// An open event stream's body, read one chunk at a time.
#[derive(Debug)]
pub struct EventBody(Body);

impl EventBody {
    /// The next chunk of the stream, or `None` once it has ended.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, ApiClientError> {
        self.0.chunk().await
    }
}

impl ApiClient {
    /// Open the event stream `request` names, as the approver of `approver`
    /// when there is one and with `approver_headers` beside it. A client that
    /// watches a run asks again when the service is alive but cannot open it.
    pub async fn subscribe(
        &self,
        request: &WireRequest,
        approver: Option<&SessionId>,
        approver_headers: &[(&'static str, String)],
    ) -> Result<EventBody, ApiClientError> {
        let open = || self.open_events(request, approver, approver_headers);
        if self.observer {
            return self
                .retry_observed(|| async { open().await.map_err(|error| (error, None)) })
                .await;
        }
        open().await
    }

    async fn open_events(
        &self,
        request: &WireRequest,
        approver: Option<&SessionId>,
        approver_headers: &[(&'static str, String)],
    ) -> Result<EventBody, ApiClientError> {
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
            #[cfg(feature = "remote-tls")]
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
                    .map_err(super::exchange::refused)?
                {
                    LocalSubscription::Opened(events) => events,
                    LocalSubscription::Refused(status) => {
                        return Err(super::exchange::status_error(status))
                    }
                };
                event_media(events.content_type())?;
                Body::Events(events)
            }
        };
        Ok(EventBody(body))
    }
}

/// Refuse an answer that is not an event stream.
fn event_media(content_type: Option<&str>) -> Result<(), ApiClientError> {
    match content_type.and_then(|value| value.split(';').next()) {
        Some("text/event-stream") => Ok(()),
        _ => Err(ApiClientError::EventContentType),
    }
}
