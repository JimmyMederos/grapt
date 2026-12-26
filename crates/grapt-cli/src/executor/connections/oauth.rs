//! Interactive browser and device-flow OAuth sign-in for provider connections.

use std::time::Duration;

use grapt_api::wire::*;
use serde_json::json;

use super::{event, protocol, Failure};
use crate::executor::remote;
use crate::{ApiClient, CliLimits, ExitClass};

/// Which sign-in to start, and whether to open its URL in a browser here.
pub(super) struct SignIn {
    /// The provider the login named, as its success reports it.
    provider: &'static str,
    service: &'static str,
    integration: &'static str,
    method: &'static str,
    open_browser: bool,
}
impl SignIn {
    /// The sign-in a login names, if it signs in rather than takes a key.
    pub(super) fn for_login(provider: &str, no_browser: bool, browser: bool) -> Option<Self> {
        let (provider, service, integration, method) = match (provider, no_browser, browser) {
            ("chatgpt", true, _) => ("chatgpt", "ChatGPT", "openai", "chatgpt-device"),
            ("chatgpt", false, _) => ("chatgpt", "ChatGPT", "openai", "chatgpt-browser"),
            ("openrouter", _, true) => (
                "openrouter",
                "OpenRouter",
                "openrouter",
                "openrouter-browser",
            ),
            _ => return None,
        };
        Some(Self {
            provider,
            service,
            integration,
            method,
            open_browser: !no_browser,
        })
    }

    /// The attempt ran out of time: what expired, and the login that renews it.
    fn expired(&self) -> Failure {
        let (what, login) = match self.method {
            "chatgpt-device" => ("device code", "chatgpt --no-browser"),
            "openrouter-browser" => ("sign-in link", "openrouter --browser"),
            _ => ("sign-in link", "chatgpt"),
        };
        let service = self.service;
        (
            ExitClass::Remote,
            format!("the {service} {what} expired before sign-in finished; run `grapt login {login}` for a new one"),
        )
    }
}

pub(super) async fn oauth(
    client: &ApiClient,
    sign_in: SignIn,
    label: Option<String>,
    connection: Option<String>,
    structured: bool,
    limits: CliLimits,
) -> Result<(), Failure> {
    let id = IntegrationIdDto::try_new(sign_in.integration.to_owned()).map_err(|_| protocol())?;
    let mut value = json!({"methodID":sign_in.method,"inputs":{}});
    if let Some(label) = label {
        value["label"] = label.into();
    }
    let body: IntegrationOAuthConnectRequestDto =
        serde_json::from_value(value).map_err(|_| protocol())?;
    // Constructors install the handler synchronously. Retain any interrupt
    // received while starting the attempt, before its id is available to cancel.
    let mut cancelled = crate::executor::signals::TerminationSignal::register().map_err(|_| {
        (
            ExitClass::Protocol,
            "sign-in cancellation could not be registered".into(),
        )
    })?;
    let response = client
        .integration_oauth(&id, connection.as_deref(), &body)
        .await
        .map_err(remote)?;
    let attempt = response.data().get().attempt_id().get().clone();
    let result = tokio::select! {
        biased;
        _ = cancelled.recv() => Err((ExitClass::Cancelled, "sign-in cancelled; check grapt auth status for its current state".into())),
        result = observe_oauth(client, &id, &attempt, response, &sign_in, structured, limits) => result,
    };
    if result.is_err() {
        let _cancel = client.integration_oauth_cancel(&id, &attempt).await;
    }
    result
}

async fn observe_oauth(
    client: &ApiClient,
    provider: &IntegrationIdDto,
    attempt: &IntegrationAttemptIdDto,
    response: IntegrationOAuthConnectResponseDto,
    sign_in: &SignIn,
    structured: bool,
    limits: CliLimits,
) -> Result<(), Failure> {
    let response = serde_json::to_value(response).map_err(|_| protocol())?;
    let data = &response["data"];
    let url = data["url"].as_str().ok_or_else(protocol)?;
    login_url(url)?;
    let user_code = client
        .integration_oauth_challenge(provider, attempt)
        .await
        .map_err(remote)?
        .user_code;
    event(structured, json!({"status":"pending","attemptID":attempt,"url":url,"userCode":user_code,"expiresAt":data["time"]["expires"]}),
        &format!("Open {url}\n{}\nWaiting for sign-in (Ctrl-C cancels)...", data["instructions"].as_str().ok_or_else(protocol)?), limits).await?;
    if sign_in.open_browser {
        crate::executor::mcp::browser(&grapt_types::Secret::new(url.to_owned())).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15 * 60);
    loop {
        let status =
            tokio::time::timeout_at(deadline, client.integration_oauth_status(provider, attempt))
                .await
                .map_err(|_| sign_in.expired())?
                .map_err(remote)?;
        let value = serde_json::to_value(status).map_err(|_| protocol())?;
        match value["data"]["status"].as_str() {
            Some("complete") => {
                return event(
                    structured,
                    json!({"status":"signed_in","provider":sign_in.provider,"attemptID":attempt}),
                    &format!("Signed in to {}.", sign_in.service),
                    limits,
                )
                .await
            }
            Some("expired") => return Err(sign_in.expired()),
            Some("failed") => {
                let reason = value["data"]["message"].as_str().ok_or_else(protocol)?;
                return Err((ExitClass::Remote, reason.into()));
            }
            Some("pending") => (),
            _ => return Err(protocol()),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn login_url(url: &str) -> Result<(), Failure> {
    if crate::executor::mcp::authorization_url(url).is_ok() {
        return Ok(());
    }
    #[cfg(feature = "loopback-testkit")]
    if url.len() <= 32768 && !url.chars().any(char::is_control) {
        if let Ok(parsed) = url::Url::parse(url) {
            if parsed.scheme() == "http"
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.fragment().is_none()
                && parsed.host_str().is_some_and(|host| {
                    host.parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
                })
            {
                return Ok(());
            }
        }
    }
    Err((ExitClass::Protocol, "sign-in URL is invalid".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expired_sign_in_names_what_expired_and_the_login_that_renews_it() {
        for (provider, no_browser, browser, expected) in [
            ("chatgpt", true, false, "the ChatGPT device code expired before sign-in finished; run `grapt login chatgpt --no-browser` for a new one"),
            ("chatgpt", false, false, "the ChatGPT sign-in link expired before sign-in finished; run `grapt login chatgpt` for a new one"),
            ("openrouter", false, true, "the OpenRouter sign-in link expired before sign-in finished; run `grapt login openrouter --browser` for a new one"),
        ] {
            let sign_in = SignIn::for_login(provider, no_browser, browser);
            let failure = sign_in.map(|sign_in| sign_in.expired());
            assert_eq!(failure, Some((ExitClass::Remote, expected.to_owned())));
        }
    }
}
