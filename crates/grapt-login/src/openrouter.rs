//! Sign in to OpenRouter in the browser. An S256 PKCE authorization returns a
//! code to an owned loopback callback, and the code is exchanged once for an
//! ordinary OpenRouter API key. The flow needs no client registration.
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use base64::Engine;
use grapt_types::Secret;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

use crate::chatgpt::SignInClient;
use crate::loopback_callback::{CallbackError, LoopbackCallback};
use crate::vault::VaultSecret;

const AUTHORIZATION: &str = "https://openrouter.ai/auth";
const EXCHANGE: &str = "https://openrouter.ai/api/v1/auth/keys";
/// How long a person has to approve the authorization in the browser.
const ALLOWANCE: Duration = Duration::from_secs(15 * 60);
/// The most bytes the exchange answer may carry.
const ANSWER_CAP: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KeySignInError {
    #[error("the browser sign-in could not open its local callback")]
    Unavailable,
    #[error("OpenRouter authorization was declined in the browser")]
    Declined,
    /// OpenRouter returns nothing this callback can authenticate when access
    /// is denied, so a decline also ends here.
    #[error("the OpenRouter authorization was not approved within 15 minutes, or was declined; start again")]
    TimedOut,
    #[error("could not reach OpenRouter; check the network and try again")]
    Unreachable,
    #[error("OpenRouter refused the authorization code (HTTP {0}); start sign-in again")]
    Refused(u16),
    #[error("OpenRouter could not exchange the authorization code (HTTP {0}); try again later")]
    Failed(u16),
    #[error("OpenRouter answered the code exchange with an unusable response")]
    Malformed,
}

/// One bound browser authorization, consumed by its sole code exchange.
pub struct BrowserKeySignIn {
    callback: LoopbackCallback,
    client: SignInClient,
    exchange: String,
    authorization: Secret<String>,
    verifier: Zeroizing<String>,
}

impl std::fmt::Debug for BrowserKeySignIn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BrowserKeySignIn(<pending>)")
    }
}

impl BrowserKeySignIn {
    /// Open the callback on an unused loopback port; OpenRouter accepts any.
    pub async fn listen(
        verifier: Secret<[u8; 32]>,
        state: Secret<[u8; 32]>,
    ) -> Result<Self, KeySignInError> {
        let client =
            crate::chatgpt::production_client().map_err(|_| KeySignInError::Unavailable)?;
        Self::new(AUTHORIZATION, EXCHANGE.into(), client, verifier, state).await
    }

    async fn new(
        authorization: &str,
        exchange: String,
        client: SignInClient,
        verifier: Secret<[u8; 32]>,
        state: Secret<[u8; 32]>,
    ) -> Result<Self, KeySignInError> {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| KeySignInError::Unavailable)?;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let state = Zeroizing::new(encode(state.expose()));
        let callback = LoopbackCallback::new(listener, "/callback", state)
            .ok_or(KeySignInError::Unavailable)?;
        let verifier = Zeroizing::new(encode(verifier.expose()));
        let challenge = encode(&Sha256::digest(verifier.as_bytes()));
        let mut url = reqwest::Url::parse(authorization).map_err(|_| KeySignInError::Malformed)?;
        url.query_pairs_mut().extend_pairs([
            ("callback_url", callback.redirect().as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", callback.state()),
            ("key_label", "Grapt"),
        ]);
        Ok(Self {
            callback,
            client,
            exchange,
            authorization: Secret::new(url.into()),
            verifier,
        })
    }

    /// Only the initiating UI receives this URL; it never enters diagnostics.
    pub fn authorization_url(&self) -> &Secret<String> {
        &self.authorization
    }

    /// Wait for the browser's approval, then exchange its code for the key.
    pub async fn wait(self) -> Result<VaultSecret, KeySignInError> {
        let code = self
            .callback
            .code(ALLOWANCE)
            .await
            .map_err(|error| match error {
                CallbackError::Refused => KeySignInError::Declined,
                CallbackError::TimedOut => KeySignInError::TimedOut,
                CallbackError::Listener | CallbackError::Exhausted => KeySignInError::Unavailable,
            })?;
        let body = serde_json::to_vec(&serde_json::json!({
            "code": code.as_str(),
            "code_verifier": self.verifier.as_str(),
            "code_challenge_method": "S256",
        }))
        .map_err(|_| KeySignInError::Malformed)?;
        let mut response = self
            .client
            .post(&self.exchange)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| KeySignInError::Unreachable)?;
        let status = response.status();
        if status.is_client_error() {
            return Err(KeySignInError::Refused(status.as_u16()));
        }
        if !status.is_success() {
            return Err(KeySignInError::Failed(status.as_u16()));
        }
        let mut answer = Zeroizing::new(Vec::new());
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| KeySignInError::Unreachable)?
        {
            if chunk.len() > ANSWER_CAP.saturating_sub(answer.len()) {
                return Err(KeySignInError::Malformed);
            }
            answer.extend_from_slice(&chunk);
        }
        let value: serde_json::Value =
            serde_json::from_slice(&answer).map_err(|_| KeySignInError::Malformed)?;
        let key = value["key"]
            .as_str()
            .filter(|key| !key.is_empty())
            .ok_or(KeySignInError::Malformed)?;
        VaultSecret::api_key(Zeroizing::new(key.to_owned())).map_err(|_| KeySignInError::Malformed)
    }
}

#[cfg(test)]
mod tests;
