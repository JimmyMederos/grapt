//! Only the engine connect API owns authentication and credential storage.
use super::*;
use crate::config::Config;
use crate::service::Commands;
use grapt_client::{Bounds, IntegrationOperation, Operation, Transport, WireRequest};
use std::{
    sync::mpsc::{self, Receiver, SyncSender},
    time::Duration,
};

pub enum Request {
    List(Option<String>),
    Key(IntegrationIdDto, Box<IntegrationKeyConnectRequestDto>),
    OAuth(IntegrationIdDto, IntegrationOAuthConnectRequestDto),
    Complete(IntegrationOAuthCompleteRequestDto),
    Cancel,
    Rename(CredentialIdDto, CredentialUpdateRequestDto),
    Remove(CredentialIdDto),
    Open(String),
}
pub enum Reply {
    Catalog(Vec<IntegrationInfoDto>, bool),
    Attempt(IntegrationOAuthAttemptDto),
    Cancelled,
    Notice(String),
    Failed(ConnectError),
}

/// Why a connection request did not complete, each with its next step.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("Connection service unavailable; reopen with Ctrl+A to retry.")]
    Unavailable(#[source] crate::service::AttachError),
    #[error("Connection service unavailable. Close and reopen to retry.")]
    Reattach(#[source] crate::service::AttachError),
    #[error("Could not start the connection worker")]
    Start(#[source] std::io::Error),
    #[error("Connection request was not confirmed. Refresh connections before retrying.")]
    Unconfirmed(#[source] grapt_client::TransportError),
    /// The service's own statement about an endpoint, with the step that fixes it.
    #[error("{}", endpoint_notice(.0))]
    Endpoint(String),
    #[error("{0}")]
    Credentials(&'static str),
    #[error("Connection request failed (HTTP {0}). Check the account details and try again.")]
    Http(u16),
    #[error("Invalid connection response or input.")]
    InvalidRequest(#[source] grapt_client::TransportError),
    #[error("Invalid connection response or input.")]
    InvalidJson(#[from] serde_json::Error),
    #[error("Invalid connection response or input.")]
    InvalidUrl(#[from] url::ParseError),
    #[error("Finish or cancel the current sign-in first.")]
    AttemptActive,
    #[error("No sign-in is active.")]
    NoAttempt,
    #[error("Cannot open this sign-in URL. Copy it into your browser manually.")]
    UnsafeUrl,
    #[error("Could not open browser. Copy the displayed URL manually.")]
    Browser(#[source] std::io::Error),
    /// Sign-in's failure as the service wrote it: it can name what the
    /// attempt left behind, such as an issued key to delete.
    #[error("{}. Press Esc to go back.", .0.trim_end_matches('.'))]
    SignInFailed(String),
    #[error("Sign-in expired. Press Esc and try again.")]
    SignInExpired,
}
pub struct Worker {
    pub requests: SyncSender<Request>,
    pub replies: Receiver<Reply>,
}
struct Api<T: Transport = Box<dyn Commands>> {
    peer: T,
    directory: Option<String>,
    attempt: Option<(IntegrationIdDto, IntegrationOAuthAttemptDto)>,
    browser: Option<std::process::Child>,
}
impl Worker {
    pub fn start(config: Config, wake: SyncSender<()>) -> Result<Self, ConnectError> {
        let (requests, incoming) = mpsc::sync_channel(2);
        let (outgoing, replies) = mpsc::sync_channel(4);
        std::thread::Builder::new()
            .name("tui-connect".into())
            .spawn(move || {
                let result = config.attach(Bounds::PRODUCTION).map(|attached| Api {
                    peer: attached.commands,
                    directory: config.directory.clone(),
                    attempt: None,
                    browser: None,
                });
                let mut api = match result {
                    Ok(api) => api,
                    Err(error) => {
                        let _ = outgoing.send(Reply::Failed(ConnectError::Unavailable(error)));
                        let _ = wake.try_send(());
                        return;
                    }
                };
                let mut next = Some(Request::List(config.directory.clone()));
                let mut polling = true;
                loop {
                    if api
                        .browser
                        .as_mut()
                        .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))))
                    {
                        api.browser = None;
                    }
                    let reply = if let Some(request) = next.take() {
                        api.execute(request)
                    } else {
                        match incoming.recv_timeout(Duration::from_secs(1)) {
                            Ok(request) => {
                                polling = true;
                                if matches!(&request, Request::Cancel)
                                    || (matches!(&request, Request::List(_))
                                        && api.attempt.is_none())
                                {
                                    let mut refreshed = config.clone();
                                    refreshed.expected = None;
                                    match refreshed.attach(Bounds::PRODUCTION) {
                                        Ok(attached) => {
                                            api.peer = attached.commands;
                                            api.execute(request)
                                        }
                                        Err(error) => Err(ConnectError::Reattach(error)),
                                    }
                                } else {
                                    api.execute(request)
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout)
                                if api.attempt.is_some() && polling =>
                            {
                                api.poll()
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                let _ = api.execute(Request::Cancel);
                                return;
                            }
                        }
                    };
                    let reply = match reply {
                        Ok(None) => continue,
                        Ok(Some(reply)) => reply,
                        Err(error) => {
                            polling = false;
                            Reply::Failed(error)
                        }
                    };
                    if outgoing.send(reply).is_err() {
                        let _ = api.execute(Request::Cancel);
                        return;
                    }
                    let _ = wake.try_send(());
                }
            })
            .map_err(ConnectError::Start)?;
        Ok(Self { requests, replies })
    }
}
impl<T: Transport> Api<T> {
    fn call(&mut self, mut request: WireRequest) -> Result<Vec<u8>, ConnectError> {
        if let Some(directory) = &self.directory {
            request = request.with_query("location[directory]", directory);
        }
        let reply = self
            .peer
            .call(&request)
            .map_err(ConnectError::Unconfirmed)?;
        if !reply.is_success()
            && !(request.operation() == Operation::Integration(IntegrationOperation::OAuthCancel)
                && reply.status == 404)
        {
            if reply.status == 400
                && request.operation() == Operation::Integration(IntegrationOperation::KeyConnect)
            {
                if let Ok(error) =
                    serde_json::from_slice::<grapt_api::wire::InvalidRequestErrorDto>(&reply.body)
                {
                    // The service's own statement about an endpoint: an
                    // unreachable server, no models, or a model with no window,
                    // each with the step that fixes it.
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_ENDPOINT_KIND
                    }) {
                        let message = error.message().get().as_str();
                        if !message.is_empty()
                            && message.len() <= 1024
                            && !message.chars().any(char::is_control)
                        {
                            return Err(ConnectError::Endpoint(message.to_owned()));
                        }
                    }
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_AZURE_CREDENTIALS_KIND
                    }) {
                        return Err(ConnectError::Credentials(
                            grapt_api::wire::INTEGRATION_AZURE_CREDENTIALS_MESSAGE,
                        ));
                    }
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_GOOGLE_ADC_KIND
                    }) {
                        return Err(ConnectError::Credentials(
                            grapt_api::wire::INTEGRATION_GOOGLE_ADC_MESSAGE,
                        ));
                    }
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_AWS_CREDENTIALS_KIND
                    }) {
                        return Err(ConnectError::Credentials(
                            grapt_api::wire::INTEGRATION_AWS_CREDENTIALS_MESSAGE,
                        ));
                    }
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_AWS_PROFILE_KIND
                    }) {
                        return Err(ConnectError::Credentials(
                            grapt_api::wire::INTEGRATION_AWS_PROFILE_MESSAGE,
                        ));
                    }
                }
            }
            return Err(ConnectError::Http(reply.status));
        }
        Ok(reply.body)
    }
    fn catalog(&mut self, changed: bool) -> Result<Reply, ConnectError> {
        let request = WireRequest::new(
            Operation::Integration(IntegrationOperation::List),
            None,
            None,
        )
        .map_err(ConnectError::InvalidRequest)?;
        let response: IntegrationListResponseDto = decode(&self.call(request)?)?;
        Ok(Reply::Catalog(
            response.data().get().as_slice().to_vec(),
            changed,
        ))
    }
    fn execute(&mut self, request: Request) -> Result<Option<Reply>, ConnectError> {
        let reply = match request {
            Request::List(directory) => {
                self.directory = directory;
                self.catalog(false)?
            }
            Request::Key(id, body) => {
                let request = WireRequest::integration(
                    Operation::Integration(IntegrationOperation::KeyConnect),
                    &id,
                    None,
                )
                .map_err(ConnectError::InvalidRequest)?;
                self.call(request.with_body(serde_json::to_vec(&body)?))?;
                self.catalog(true)?
            }
            Request::OAuth(id, body) => {
                if self.attempt.is_some() {
                    return Err(ConnectError::AttemptActive);
                }
                let request = WireRequest::integration(
                    Operation::Integration(IntegrationOperation::OAuthConnect),
                    &id,
                    None,
                )
                .map_err(ConnectError::InvalidRequest)?;
                let response: IntegrationOAuthConnectResponseDto =
                    decode(&self.call(request.with_body(serde_json::to_vec(&body)?))?)?;
                self.attempt = Some((id, response.data().get().clone()));
                Reply::Attempt(response.data().get().clone())
            }
            Request::Complete(body) => {
                let (id, attempt) = self.attempt.as_ref().ok_or(ConnectError::NoAttempt)?;
                let request = WireRequest::integration(
                    Operation::Integration(IntegrationOperation::OAuthComplete),
                    id,
                    Some(attempt.attempt_id().get()),
                )
                .map_err(ConnectError::InvalidRequest)?;
                self.call(request.with_body(serde_json::to_vec(&body)?))?;
                return self.poll().map(|reply| {
                    reply
                        .or_else(|| Some(Reply::Notice("Waiting for sign-in… Esc cancels.".into())))
                });
            }
            Request::Cancel => {
                if let Some((id, attempt)) = &self.attempt {
                    let request = WireRequest::integration(
                        Operation::Integration(IntegrationOperation::OAuthCancel),
                        id,
                        Some(attempt.attempt_id().get()),
                    )
                    .map_err(ConnectError::InvalidRequest)?;
                    self.call(request)?;
                    self.attempt = None;
                }
                Reply::Cancelled
            }
            Request::Rename(id, body) => {
                let request = WireRequest::credential(
                    Operation::Integration(IntegrationOperation::CredentialRename),
                    &id,
                )
                .map_err(ConnectError::InvalidRequest)?;
                self.call(request.with_body(serde_json::to_vec(&body)?))?;
                self.catalog(true)?
            }
            Request::Remove(id) => {
                let request = WireRequest::credential(
                    Operation::Integration(IntegrationOperation::CredentialRemove),
                    &id,
                )
                .map_err(ConnectError::InvalidRequest)?;
                self.call(request)?;
                self.catalog(true)?
            }
            Request::Open(url) => {
                if self
                    .browser
                    .as_mut()
                    .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
                {
                    return Ok(Some(Reply::Notice(
                        "Browser already opened. Complete sign-in, then return here.".into(),
                    )));
                }
                self.browser = Some(open(&url)?);
                Reply::Notice("Browser opened. Complete sign-in, then return here.".into())
            }
        };
        Ok(Some(reply))
    }
    fn poll(&mut self) -> Result<Option<Reply>, ConnectError> {
        let (id, attempt) = self.attempt.as_ref().ok_or(ConnectError::NoAttempt)?;
        let request = WireRequest::integration(
            Operation::Integration(IntegrationOperation::OAuthStatus),
            id,
            Some(attempt.attempt_id().get()),
        )
        .map_err(ConnectError::InvalidRequest)?;
        let response: IntegrationOAuthStatusResponseDto = decode(&self.call(request)?)?;
        match response.data().get().clone() {
            IntegrationAttemptStatusDto::Pending(_) => Ok(None),
            IntegrationAttemptStatusDto::Complete(_) => {
                self.attempt = None;
                Ok(Some(self.catalog(true)?))
            }
            // The server's reason can name what sign-in left behind, such as an
            // issued key the person must delete, so it is shown as written.
            IntegrationAttemptStatusDto::Failed(failed) => {
                self.attempt = None;
                Ok(Some(Reply::Failed(ConnectError::SignInFailed(
                    failed.message().get().as_str().to_owned(),
                ))))
            }
            IntegrationAttemptStatusDto::Expired(_) => {
                self.attempt = None;
                Ok(Some(Reply::Failed(ConnectError::SignInExpired)))
            }
        }
    }
}
fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, ConnectError> {
    Ok(serde_json::from_slice(bytes)?)
}
fn open(value: &str) -> Result<std::process::Child, ConnectError> {
    let url = url::Url::parse(value)?;
    if value.chars().any(char::is_control)
        || !url.username().is_empty()
        || url.password().is_some()
        || !(url.scheme() == "https"
            || (url.scheme() == "http"
                && url
                    .host_str()
                    .is_some_and(|h| matches!(h, "127.0.0.1" | "localhost" | "[::1]"))))
    {
        return Err(ConnectError::UnsafeUrl);
    }
    #[cfg(windows)]
    let mut command = {
        let mut c = std::process::Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");
    command
        .arg(value)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(ConnectError::Browser)
}

#[cfg(test)]
mod tests;

/// An endpoint refusal as the pane shows it: the service's sentence, first
/// letter raised.
fn endpoint_notice(message: &str) -> String {
    let mut chars = message.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect::<String>() + "."
    })
}
