//! One request's execution: to a loopback endpoint, to a remote service, or
//! to a service in this process. Whichever carries it, the request is the
//! contract's, its credential and headers are the same, and its answer is
//! read under the same bounds.
use std::time::Duration;

use crate::contract::{Operation, SessionOperation};
use crate::transport::WireRequest;
use grapt_api::LocalError;
use http::StatusCode;
use serde::de::DeserializeOwned;

use super::reread::Attempt;
use super::{ApiClient, ApiClientError, Backend, MAX_ERROR_BODY_BYTES, MAX_RESPONSE_BODY_BYTES};

/// One request about to be sent, with the headers and allowance its call
/// adds.
#[derive(Debug)]
pub struct Exchange<'a> {
    client: &'a ApiClient,
    request: WireRequest,
    headers: Vec<(&'static str, String)>,
    timeout: Option<Duration>,
    /// The most bytes of the answer this call reads.
    limit: usize,
}

/// An answer's status and its body, still to be read under a bound.
#[derive(Debug)]
pub struct Reply {
    status: StatusCode,
    retry_after: Option<Duration>,
    body: Body,
}

#[derive(Debug)]
pub(super) enum Body {
    Loopback(super::AsyncReply),
    #[cfg(feature = "remote-tls")]
    Remote(super::TlsReply),
    /// Read whole by the host under the call's own bounds.
    Local(Option<Vec<u8>>),
    Events(super::LocalEvents),
}

impl ApiClient {
    /// `request`, ready to send, for a call that sets its own allowance,
    /// headers or response bound.
    pub fn exchange(&self, request: &WireRequest) -> Exchange<'_> {
        let mut exchange = Exchange {
            client: self,
            request: request.clone(),
            headers: Vec::new(),
            timeout: operation_allowance(request.operation()),
            limit: MAX_RESPONSE_BODY_BYTES,
        };
        if request.operation() == Operation::Session(SessionOperation::Active) {
            exchange = exchange
                .header("x-grapt-active-capabilities", "provider-waiting")
                .header("x-grapt-active-capabilities", "woken-by");
        }
        exchange
    }

    pub(super) async fn exchange_json<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        self.exchange_json_within(request, None)
            .await
            .map_err(|(error, _)| error)
    }

    /// As [`Self::exchange_json`], under at most `allowance` when one is
    /// given; a refusal keeps the `Retry-After` it named.
    pub(super) async fn exchange_json_within<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
        allowance: Option<Duration>,
    ) -> Attempt<R> {
        self.within_body_bound(request)
            .map_err(|error| (error, None))?;
        let mut exchange = self.exchange(request);
        if let Some(allowance) = allowance {
            exchange = exchange.timeout(allowance.min(self.request_allowance));
        }
        let reply = exchange.send().await.map_err(|error| (error, None))?;
        let retry_after = reply.retry_after();
        let reply = json_response(reply)
            .await
            .map_err(|error| (error, retry_after))?;
        let body = bounded_body(reply, MAX_RESPONSE_BODY_BYTES)
            .await
            .map_err(|error| (error, None))?;
        serde_json::from_slice(&body).map_err(|_| (ApiClientError::Decode, None))
    }

    /// The service's own answer to `request`, a refusal like any other, and
    /// its body as received. Sent once: no failure of it is ever reissued.
    /// A body past the bound is refused as [`ApiClientError::PromptBound`]
    /// before anything is sent, and a refusal keeps its status when its own
    /// body cannot be read.
    pub async fn answer(
        &self,
        request: &WireRequest,
    ) -> Result<(StatusCode, Vec<u8>), ApiClientError> {
        self.within_body_bound(request)
            .map_err(|_| ApiClientError::PromptBound)?;
        let reply = self.exchange(request).send().await?;
        let status = reply.status();
        match bounded_body(reply, MAX_RESPONSE_BODY_BYTES).await {
            Ok(body) => Ok((status, body)),
            Err(_) if status.as_u16() >= 400 => Err(ApiClientError::Status(status)),
            Err(error) => Err(error),
        }
    }

    pub(super) fn within_body_bound(&self, request: &WireRequest) -> Result<(), ApiClientError> {
        let maximum = self.body_bound;
        if request.body().map_or(0, <[u8]>::len) > maximum {
            return Err(ApiClientError::ResponseTooLarge { maximum });
        }
        Ok(())
    }
}

impl Exchange<'_> {
    /// Send a request expecting an empty success response.
    pub async fn send_empty(self) -> Result<(), ApiClientError> {
        self.client.within_body_bound(&self.request)?;
        let reply = self.limit(MAX_ERROR_BODY_BYTES).send().await?;
        let reply = json_response(reply).await?;
        if bounded_body(reply, 1).await?.is_empty() {
            Ok(())
        } else {
            Err(ApiClientError::Decode)
        }
    }

    pub fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }

    /// Read at most `limit` bytes of the answer. A service in this process
    /// stops reading there, so an answer is never held past what its call
    /// reads; a socket's answer streams, bounded where the body is read.
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// The whole exchange's allowance, in place of the client's own.
    pub fn timeout(mut self, allowance: Duration) -> Self {
        self.timeout = Some(allowance);
        self
    }

    pub async fn send(self) -> Result<Reply, ApiClientError> {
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
                    retry_after: head.retry_after,
                    body: Body::Loopback(body),
                })
            }
            #[cfg(feature = "remote-tls")]
            Backend::Remote(remote) => {
                let (status, retry_after, body) = remote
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
                    retry_after,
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
                    .map_err(refused)?;
                Ok(Reply {
                    status: status(reply.status)?,
                    retry_after: reply.retry_after,
                    body: Body::Local(Some(reply.body)),
                })
            }
        }
    }
}

impl Reply {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub(super) fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }
}

impl Body {
    pub(super) async fn chunk(&mut self) -> Result<Option<Vec<u8>>, ApiClientError> {
        match self {
            Body::Loopback(body) => body.chunk().await.map_err(ApiClientError::Transport),
            #[cfg(feature = "remote-tls")]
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
        Operation::Session(SessionOperation::Create)
            | Operation::Session(SessionOperation::ModelSelect)
    )
    .then_some(grapt_api::wire::SESSION_MODEL_SELECT_ALLOWANCE)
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

/// A status a service in this process refused with, as received.
pub(super) fn status_error(status: u16) -> ApiClientError {
    match StatusCode::from_u16(status) {
        Ok(status) => ApiClientError::Status(status),
        Err(_) => ApiClientError::Decode,
    }
}

/// A local host outcome. A refusal past its bound or unreadable is still the refusal; a success
/// past its bound is a response too large to read.
pub(super) fn refused(error: LocalError) -> ApiClientError {
    match error {
        LocalError::RefusalUnread { status, source } => match StatusCode::from_u16(status) {
            Ok(status) => ApiClientError::LocalStatus {
                status,
                source: *source,
            },
            Err(_) => ApiClientError::Decode,
        },
        LocalError::TooLarge { status, .. } if !(200..300).contains(&status) => {
            status_error(status)
        }
        LocalError::TooLarge { bound, .. } => ApiClientError::ResponseTooLarge { maximum: bound },
        other => ApiClientError::Local(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[tokio::test]
    async fn session_activity_opts_in_to_its_optional_fields_on_the_wire(
    ) -> Result<(), Box<dyn Error>> {
        use crate::api::{ClientEndpoint, REQUEST_ALLOWANCE};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint =
            ClientEndpoint::attributed_loopback(&format!("http://{}", listener.local_addr()?))?;
        let client =
            ApiClient::loopback(endpoint, None, 1024, REQUEST_ALLOWANCE, REQUEST_ALLOWANCE)?;
        let session = "ses_a".parse()?;
        let serve = async {
            let (mut stream, _) = listener.accept().await?;
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                assert!(head.len() < 8192);
                head.push(stream.read_u8().await?);
            }
            let body = r#"{"data":{"ses_a":{"type":"running","providerWaiting":true,"wokenBy":"msg_shell_wake_1"}}}"#;
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            stream.write_all(reply.as_bytes()).await?;
            Ok::<_, std::io::Error>(head)
        };
        let (head, activity) = tokio::join!(
            tokio::time::timeout(REQUEST_ALLOWANCE, serve),
            client.session_activity(&session)
        );
        let head = String::from_utf8(head??)?;
        assert!(
            head.starts_with("GET /api/session/active HTTP/1.1\r\n"),
            "{head}"
        );
        for asked in ["provider-waiting", "woken-by"] {
            let header = format!("x-grapt-active-capabilities: {asked}");
            assert!(
                head.lines().any(|line| line.eq_ignore_ascii_case(&header)),
                "{head}"
            );
        }
        let row = activity?.ok_or("the Session is active")?;
        assert!(row.provider_waiting);
        assert_eq!(
            row.woken_by,
            crate::wire::MessageWireId::parse("msg_shell_wake_1".to_owned())
        );
        Ok(())
    }

    #[test]
    fn a_selection_is_allowed_the_services_whole_refresh_wait() {
        for operation in [
            Operation::Session(SessionOperation::Create),
            Operation::Session(SessionOperation::ModelSelect),
        ] {
            assert!(operation_allowance(operation)
                .is_some_and(|allowance| allowance > grapt_api::wire::SESSION_MODEL_REFRESH_WAIT));
        }
    }

    #[test]
    fn an_unreadable_refusal_keeps_its_cli_status_and_cause() {
        let old = ApiClientError::Status(StatusCode::UNAUTHORIZED);
        let err = refused(grapt_api::LocalError::RefusalUnread {
            status: 401,
            source: Box::new(grapt_api::LocalError::TimedOut),
        });
        assert_eq!(err.to_string(), old.to_string());
        assert!(matches!(
            err,
            ApiClientError::LocalStatus {
                status: StatusCode::UNAUTHORIZED,
                ..
            }
        ));
        assert_eq!(
            err.source()
                .and_then(|cause| cause.downcast_ref::<grapt_api::LocalError>()),
            Some(&grapt_api::LocalError::TimedOut)
        );
    }
}
