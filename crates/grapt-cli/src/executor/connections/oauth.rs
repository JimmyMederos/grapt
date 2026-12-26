//! Interactive browser and device-flow OAuth sign-in for provider connections.

use std::path::Path;
use std::time::Duration;

use grapt_api::wire::*;
use serde_json::json;

use super::{event, protocol, Failure};
use crate::executor::remote;
use crate::operator_text::command_argument;
use crate::{ApiClient, CliLimits, ExitClass};

/// The service gives a sign-in 15 minutes. Waiting a little longer hears its
/// own verdict on one that runs out.
const OBSERVE_WITHIN: Duration = Duration::from_secs(15 * 60 + 30);

/// Which sign-in to start, and whether to open its URL in a browser here.
pub(super) struct SignIn {
    /// The provider the login named, as its success reports it.
    provider: &'static str,
    service: &'static str,
    integration: &'static str,
    method: &'static str,
    open_browser: bool,
    /// The login's own `--profile`, and its `--id` and `--label`, as a command
    /// that repeats it spells them.
    profile: String,
    names: String,
}
impl SignIn {
    /// The sign-in a login names, if it signs in rather than takes a key.
    pub(super) fn for_login(
        provider: &str,
        no_browser: bool,
        browser: bool,
        profile: Option<&Path>,
    ) -> Option<Self> {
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
            profile: flag("--profile", profile.map(Path::to_string_lossy).as_deref()),
            names: String::new(),
        })
    }

    /// The same sign-in, for the connection its login names.
    fn named(mut self, connection: Option<&str>, label: Option<&str>) -> Self {
        self.names = flag("--id", connection) + &flag("--label", label);
        self
    }

    /// The login that starts this sign-in again.
    fn again(&self) -> String {
        let login = match self.method {
            "chatgpt-device" => "chatgpt --no-browser",
            "openrouter-browser" => "openrouter --browser",
            _ => "chatgpt",
        };
        format!("grapt login {login}{}{}", self.profile, self.names)
    }

    /// The service says nobody signed in in time.
    fn expired(&self) -> Failure {
        let what = match self.method {
            "chatgpt-device" => "device code",
            _ => "sign-in link",
        };
        (
            ExitClass::Remote,
            format!(
                "the {} {what} expired before sign-in finished; run `{}` for a new one",
                self.service,
                self.again()
            ),
        )
    }

    /// The service never said how it ended: it may still be saving a sign-in.
    fn unconfirmed(&self) -> Failure {
        (
            ExitClass::Remote,
            format!(
                "waited too long to confirm the {} sign-in, which may have finished; check `grapt auth status{}`, and if it is not connected run `{}`",
                self.service,
                self.profile,
                self.again()
            ),
        )
    }
}

fn flag(name: &str, value: Option<&str>) -> String {
    value.map_or_else(String::new, |value| {
        format!(" {name} {}", command_argument(value, cfg!(windows)))
    })
}

pub(super) async fn oauth(
    client: &ApiClient,
    sign_in: SignIn,
    label: Option<String>,
    connection: Option<String>,
    structured: bool,
    limits: CliLimits,
) -> Result<(), Failure> {
    let sign_in = sign_in.named(connection.as_deref(), label.as_deref());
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
    let deadline = tokio::time::Instant::now() + OBSERVE_WITHIN;
    loop {
        let status =
            tokio::time::timeout_at(deadline, client.integration_oauth_status(provider, attempt))
                .await
                .map_err(|_| sign_in.unconfirmed())?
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
    fn a_sign_in_that_ran_out_names_what_to_run_on_the_same_connection() {
        let profile = Some(Path::new("work"));
        for (provider, no_browser, browser, what, login) in [
            (
                "chatgpt",
                true,
                false,
                "device code",
                "chatgpt --no-browser",
            ),
            ("chatgpt", false, false, "sign-in link", "chatgpt"),
            (
                "openrouter",
                false,
                true,
                "sign-in link",
                "openrouter --browser",
            ),
        ] {
            let sign_in = SignIn::for_login(provider, no_browser, browser, profile);
            let named = sign_in.map(|it| it.named(Some("mine"), Some("My work")));
            let reasons = named.map(|it| (it.expired().1, it.unconfirmed().1));
            let (expired, unconfirmed) = reasons.unwrap_or_default();
            let again = format!("`grapt login {login} --profile work --id mine --label 'My work'`");
            assert!(expired.contains(&format!("{what} expired")), "{expired}");
            assert!(expired.contains(&again), "{expired}");
            // The service may still be saving it, so nothing is said to have expired.
            assert!(!unconfirmed.contains("expired"), "{unconfirmed}");
            assert!(unconfirmed.contains("`grapt auth status --profile work`"));
            assert!(unconfirmed.contains(&again), "{unconfirmed}");
        }
        let plain = SignIn::for_login("chatgpt", false, false, None);
        assert!(plain.is_some_and(|it| it.expired().1.contains("`grapt login chatgpt`")));
    }
}
