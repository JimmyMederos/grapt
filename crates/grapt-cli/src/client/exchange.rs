//! One request's execution: to a loopback endpoint, to a remote service, or
//! to a service in this process. Whichever carries it, the request is the
//! contract's, its credential and headers are the same, and its answer is
//! read under the same bounds.
use std::time::Duration;

use grapt_client_transport::contract::Operation;
use grapt_client_transport::transport::WireRequest;
use http::StatusCode;
use serde::de::DeserializeOwned;

use super::{ApiClient, ApiClientError, Backend, MAX_ERROR_BODY_BYTES, MAX_RESPONSE_BODY_BYTES};

/// One request about to be sent, with the headers and allowance its call
/// adds.
pub(crate) struct Exchange<'a> {
    client: &'a ApiClient,
    request: WireRequest,
    headers: Vec<(&'static str, String)>,
    timeout: Option<Duration>,
    /// The most bytes of the answer this call reads.
    limit: usize,
}

/// An answer's status and its body, still to be read under a bound.
pub(crate) struct Reply {
    status: StatusCode,
    body: Body,
}

#[derive(Debug)]
pub(super) enum Body {
    Loopback(super::AsyncReply),
    Remote(super::TlsReply),
    /// Read whole by the host under the call's own bounds.
    Local(Option<Vec<u8>>),
    Events(super::LocalEvents),
}

impl ApiClient {
    /// `request`, ready to send, for a call that sets its own allowance,
    /// headers or response bound.
    pub(crate) fn exchange(&self, request: &WireRequest) -> Exchange<'_> {
        Exchange {
            client: self,
            request: request.clone(),
            headers: Vec::new(),
            timeout: operation_allowance(request.operation()),
            limit: MAX_RESPONSE_BODY_BYTES,
        }
    }

    pub(super) async fn exchange_json<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        self.within_body_bound(request)?;
        let reply = json_response(self.exchange(request).send().await?).await?;
        let body = bounded_body(reply, MAX_RESPONSE_BODY_BYTES).await?;
        serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)
    }

    pub(super) async fn exchange_empty(&self, request: &WireRequest) -> Result<(), ApiClientError> {
        self.within_body_bound(request)?;
        let reply = self
            .exchange(request)
            .limit(MAX_ERROR_BODY_BYTES)
            .send()
            .await?;
        let reply = json_response(reply).await?;
        if bounded_body(reply, 1).await?.is_empty() {
            Ok(())
        } else {
            Err(ApiClientError::Decode)
        }
    }

    fn within_body_bound(&self, request: &WireRequest) -> Result<(), ApiClientError> {
        let maximum = self.limits.values().stdin_bytes;
        if request.body().map_or(0, <[u8]>::len) > maximum {
            return Err(ApiClientError::ResponseTooLarge { maximum });
        }
        Ok(())
    }
}

impl Exchange<'_> {
    pub(crate) fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }

    /// Read at most `limit` bytes of the answer. A service in this process
    /// stops reading there, so an answer is never held past what its call
    /// reads; a socket's answer streams, bounded where the body is read.
    pub(crate) fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// The whole exchange's allowance, in place of the client's own.
    pub(crate) fn timeout(mut self, allowance: Duration) -> Self {
        self.timeout = Some(allowance);
        self
    }

    pub(crate) async fn send(self) -> Result<Reply, ApiClientError> {
        match &self.client.backend {
            Backend::Loopback(loopback) => {
                let allowance = self.timeout.unwrap_or(self.client.request_allowance);
                let (head, body) = self
                    .client
                    .open_loopback(
                        loopback,
                        &self.request,
                        &self.headers,
                        "application/json",
                        super::ReplyAllowance::Total(allowance),
                    )
                    .await?;
                Ok(Reply {
                    status: status(head.status)?,
                    body: Body::Loopback(body),
                })
            }
            Backend::Remote(remote) => {
                let (status, body) = remote
                    .send(
                        self.client.endpoint.locate(&self.request)?,
                        &self.request,
                        &self.headers,
                        self.timeout,
                    )
                    .await
                    .map_err(ApiClientError::Transport)?;
                Ok(Reply {
                    status,
                    body: Body::Remote(body),
                })
            }
            Backend::InProcess(local) => {
                let allowance = self.timeout.unwrap_or(self.client.request_allowance);
                let bounds = grapt_api::ReplyBounds {
                    success: self.limit,
                    refusal: self.limit.min(MAX_ERROR_BODY_BYTES),
                };
                let reply = local
                    .exchange(&self.request, &self.headers, bounds, allowance)
                    .await
                    .map_err(super::in_process::refused)?;
                Ok(Reply {
                    status: status(reply.status)?,
                    body: Body::Local(Some(reply.body)),
                })
            }
        }
    }
}

impl Reply {
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }
}

impl Body {
    pub(super) async fn chunk(&mut self) -> Result<Option<Vec<u8>>, ApiClientError> {
        match self {
            Body::Loopback(body) => body.chunk().await.map_err(ApiClientError::Transport),
            Body::Remote(body) => body.chunk().await.map_err(ApiClientError::Transport),
            Body::Local(body) => Ok(body.take()),
            Body::Events(events) => events.next().await.map_err(ApiClientError::Local),
        }
    }
}

/// An operation whose service answer may take longer than the client's own
/// allowance. A selection naming a model still being discovered waits for it.
fn operation_allowance(operation: Operation) -> Option<Duration> {
    matches!(
        operation,
        Operation::SessionCreate | Operation::SessionModelSelect
    )
    .then_some(grapt_api::u3a::SESSION_MODEL_SELECT_ALLOWANCE)
}

/// A status as received; one outside the HTTP range is not an answer.
pub(super) fn status(code: u16) -> Result<StatusCode, ApiClientError> {
    StatusCode::from_u16(code).map_err(|_| ApiClientError::Decode)
}

pub(super) async fn bounded_body(
    mut reply: Reply,
    maximum: usize,
) -> Result<Vec<u8>, ApiClientError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = reply.body.chunk().await? {
        let next = bytes.len().saturating_add(chunk.len());
        if next > maximum {
            return Err(ApiClientError::ResponseTooLarge { maximum });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(super) async fn json_response(reply: Reply) -> Result<Reply, ApiClientError> {
    if reply.status().is_success() {
        return Ok(reply);
    }
    let status = reply.status();
    let detail = bounded_body(reply, MAX_ERROR_BODY_BYTES)
        .await
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|value| !value.is_empty());
    Err(match detail {
        Some(detail) if super::provider_setup(status, &detail) => ApiClientError::ProviderSetup,
        Some(detail) => ApiClientError::StatusDetail { status, detail },
        None => ApiClientError::Status(status),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selection_is_allowed_the_services_whole_refresh_wait() {
        for operation in [Operation::SessionCreate, Operation::SessionModelSelect] {
            assert!(operation_allowance(operation)
                .is_some_and(|allowance| allowance > grapt_api::u3a::SESSION_MODEL_REFRESH_WAIT));
        }
    }
}
