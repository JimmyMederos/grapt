//! The existing issuer owner serves either browser PKCE or device approval.

use super::{ChatGptEndpoints, OAuthChallengeError};
use grapt_login::chatgpt;
use grapt_types::{ClockAuthority, Secret};

impl std::fmt::Debug for Challenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Device(_) => f.write_str("Challenge::Device(<redacted>)"),
            Self::Browser(_) => f.write_str("Challenge::Browser(<redacted>)"),
        }
    }
}

pub enum Challenge {
    Device(chatgpt::DeviceCode),
    Browser(chatgpt::BrowserSignIn),
}

impl ChatGptEndpoints {
    async fn browser(
        &self,
        verifier: Secret<[u8; 32]>,
        state: Secret<[u8; 32]>,
    ) -> Result<chatgpt::BrowserSignIn, chatgpt::SignInError> {
        #[cfg(feature = "loopback-testkit")]
        if self.issuer != chatgpt::ISSUER {
            return chatgpt::BrowserSignIn::listen_loopback(&self.issuer, verifier, state).await;
        }
        chatgpt::BrowserSignIn::listen(verifier, state).await
    }
}

impl Challenge {
    pub async fn start<F>(
        method: &str,
        endpoints: &ChatGptEndpoints,
        mut draw_256: F,
    ) -> Result<Self, OAuthChallengeError>
    where
        F: FnMut() -> Option<Secret<[u8; 32]>>,
    {
        if method == "chatgpt-browser" {
            let verifier = draw_256().ok_or(OAuthChallengeError::EntropyUnavailable)?;
            let state = draw_256().ok_or(OAuthChallengeError::EntropyUnavailable)?;
            return endpoints
                .browser(verifier, state)
                .await
                .map(Self::Browser)
                .map_err(|_| OAuthChallengeError::BrowserStartFailed);
        }
        chatgpt::request_code(endpoints.client(), endpoints.issuer())
            .await
            .map(Self::Device)
            .map_err(|_| OAuthChallengeError::AuthorizationFailed)
    }

    pub fn user_code(&self) -> Option<&str> {
        match self {
            Self::Device(code) => Some(&code.user_code),
            Self::Browser(_) => None,
        }
    }

    pub fn public(&self) -> (&str, String) {
        match self {
            Self::Device(code) => (
                &code.verification_url,
                format!(
                    "Enter {} in your browser to sign in with ChatGPT.",
                    code.user_code
                ),
            ),
            Self::Browser(flow) => (
                flow.authorization_url().expose(),
                "Complete sign-in in your browser, then return to Grapt.".into(),
            ),
        }
    }

    pub async fn tokens(
        self,
        endpoints: &ChatGptEndpoints,
        clock: &(dyn ClockAuthority + Sync),
    ) -> Result<chatgpt::Tokens, chatgpt::SignInError> {
        match self {
            Self::Device(code) => {
                chatgpt::wait_for_approval(endpoints.client(), endpoints.issuer(), &code, clock)
                    .await
            }
            Self::Browser(flow) => flow.wait(endpoints.client(), clock).await,
        }
    }
}
