//! One request's execution: over HTTP to the endpoint, or to a service in
//! this process. Either way the request is the contract's, its credential and
//! headers are the same, and its answer is read under the same bounds.
use std::time::Duration;

use grapt_client_transport::transport::WireRequest;
use reqwest::StatusCode;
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
pub(crate) enum Reply {
    Http(reqwest::Response),
    /// Read whole by the host under the call's own bounds.
    Local {
        status: StatusCode,
        body: Option<Vec<u8>>,
    },
}

impl ApiClient {
    /// `request`, ready to send, for a call that sets its own allowance,
    /// headers or response bound.
    pub(crate) fn exchange(&self, request: &WireRequest) -> Exchange<'_> {
        Exchange {
            client: self,
            request: request.clone(),
            headers: Vec::new(),
            timeout: None,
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
        // A success here has no body, and a refusal's body is never read.
        let reply = self.exchange(request).limit(1).send().await?;
        if !reply.status().is_success() {
            return Err(ApiClientError::Status(reply.status()));
        }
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
    /// reads; HTTP reads stream, bounded where the body is read.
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
            Backend::Http(http) => {
                let (method, url) = self.client.endpoint.address(&self.request)?;
                let mut builder = http.authorized(http.client.request(method, url));
                if let Some(body) = self.request.body() {
                    builder = builder
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .body(body.to_vec());
                }
                for (name, value) in &self.headers {
                    builder = builder.header(*name, value);
                }
                if let Some(allowance) = self.timeout {
                    builder = builder.timeout(allowance);
                }
                builder
                    .send()
                    .await
                    .map(Reply::Http)
                    .map_err(ApiClientError::Transport)
            }
            Backend::InProcess(local) => {
                let request = local.request(&self.request, &self.headers, "application/json");
                let allowance = self.timeout.unwrap_or(local.request_allowance());
                let reply = local.exchange(request, self.limit, allowance).await?;
                Ok(Reply::Local {
                    status: StatusCode::from_u16(reply.status)
                        .map_err(|_| ApiClientError::Decode)?,
                    body: Some(reply.body),
                })
            }
        }
    }
}

impl Reply {
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::Http(response) => response.status(),
            Self::Local { status, .. } => *status,
        }
    }

    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, ApiClientError> {
        match self {
            Self::Http(response) => Ok(response
                .chunk()
                .await
                .map_err(ApiClientError::Transport)?
                .map(|chunk| chunk.to_vec())),
            Self::Local { body, .. } => Ok(body.take()),
        }
    }
}

pub(super) async fn bounded_body(
    mut reply: Reply,
    maximum: usize,
) -> Result<Vec<u8>, ApiClientError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = reply.chunk().await? {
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
