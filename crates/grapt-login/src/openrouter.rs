//! Sign in to OpenRouter in the browser. An S256 PKCE authorization returns a
//! code to an owned loopback callback, and the code is exchanged once for an
//! ordinary OpenRouter API key. The flow needs no client registration.
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use base64::Engine;
use grapt_types::Secret;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

use crate::loopback_callback::{Binding, CallbackError, LoopbackCallback};
use crate::vault::VaultSecret;

const AUTHORIZATION: &str = "https://openrouter.ai/auth";
const EXCHANGE: &str = "https://openrouter.ai/api/v1/auth/keys";
/// The most bytes the exchange answer may carry.
const ANSWER_CAP: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KeySignInError {
    #[error("the browser sign-in could not open its local callback")]
    Unavailable,
    #[error("OpenRouter authorization was declined in the browser")]
    Declined,
    #[error("the OpenRouter authorization was not approved in time; start sign-in again")]
    TimedOut,
    #[error("could not reach OpenRouter; check the network and try again")]
    Unreachable,
    #[error("OpenRouter refused the authorization code (HTTP {0}); start sign-in again")]
    Refused(u16),
    #[error("OpenRouter could not exchange the authorization code (HTTP {0}); try again later")]
    Failed(u16),
    #[error("OpenRouter answered the code exchange with an unusable response")]
    Malformed,
    #[error("OpenRouter's answer to the code exchange was cut off")]
    Interrupted,
}

impl KeySignInError {
    /// Whether a failed code exchange may have left an issued key this
    /// sign-in never received. A refused code issued nothing, and the
    /// approval's own failures come before any exchange.
    pub fn may_have_issued_key(self) -> bool {
        matches!(
            self,
            Self::Unreachable | Self::Failed(_) | Self::Malformed | Self::Interrupted
        )
    }
}

/// One bound browser authorization, waiting for its approval.
pub struct BrowserKeySignIn {
    callback: LoopbackCallback,
    exchange: Exchange,
    authorization: Secret<String>,
}

/// An approved authorization, consumed by its sole code exchange.
pub struct ApprovedKeySignIn {
    exchange: Exchange,
    code: Zeroizing<String>,
}

struct Exchange {
    client: reqwest::Client,
    url: String,
    verifier: Zeroizing<String>,
}

/// The exchange answer; only the key is read, straight into wiped memory.
#[derive(Deserialize)]
struct Issued {
    #[serde(deserialize_with = "wiped")]
    key: Zeroizing<String>,
}

fn wiped<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(input).map(Zeroizing::new)
}

impl std::fmt::Debug for BrowserKeySignIn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BrowserKeySignIn(<pending>)")
    }
}

impl std::fmt::Debug for ApprovedKeySignIn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ApprovedKeySignIn(<approved>)")
    }
}

impl BrowserKeySignIn {
    /// Open the callback on an unused loopback port; OpenRouter accepts any.
    pub async fn listen(
        verifier: Secret<[u8; 32]>,
        nonce: Secret<[u8; 32]>,
    ) -> Result<Self, KeySignInError> {
        let client = crate::https_client::bounded(true).map_err(|_| KeySignInError::Unavailable)?;
        Self::new(AUTHORIZATION, EXCHANGE.into(), client, verifier, nonce).await
    }

    async fn new(
        authorization: &str,
        exchange: String,
        client: reqwest::Client,
        verifier: Secret<[u8; 32]>,
        nonce: Secret<[u8; 32]>,
    ) -> Result<Self, KeySignInError> {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| KeySignInError::Unavailable)?;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        // OpenRouter returns no state on a denial, so the callback path carries the nonce.
        let nonce = Zeroizing::new(encode(nonce.expose()));
        let callback = LoopbackCallback::new(listener, "/callback", nonce, Binding::Path)
            .ok_or(KeySignInError::Unavailable)?;
        let verifier = Zeroizing::new(encode(verifier.expose()));
        let challenge = encode(&Sha256::digest(verifier.as_bytes()));
        let mut url = reqwest::Url::parse(authorization).map_err(|_| KeySignInError::Malformed)?;
        url.query_pairs_mut().extend_pairs([
            ("callback_url", callback.redirect().as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("key_label", "Grapt"),
        ]);
        Ok(Self {
            callback,
            exchange: Exchange {
                client,
                url: exchange,
                verifier,
            },
            authorization: Secret::new(url.into()),
        })
    }

    /// Only the initiating UI receives this URL; it never enters diagnostics.
    pub fn authorization_url(&self) -> &Secret<String> {
        &self.authorization
    }

    /// Wait up to `allowance` for the browser's approval. No key exists yet.
    pub async fn approved(self, allowance: Duration) -> Result<ApprovedKeySignIn, KeySignInError> {
        let code = self
            .callback
            .code(allowance)
            .await
            .map_err(|error| match error {
                CallbackError::Refused => KeySignInError::Declined,
                CallbackError::TimedOut => KeySignInError::TimedOut,
                CallbackError::Listener | CallbackError::Exhausted => KeySignInError::Unavailable,
            })?;
        Ok(ApprovedKeySignIn {
            exchange: self.exchange,
            code,
        })
    }
}

impl ApprovedKeySignIn {
    /// Exchange the approval's code for the key OpenRouter issues.
    pub async fn exchange(self) -> Result<VaultSecret, KeySignInError> {
        let Self { exchange, code } = self;
        let body = serde_json::to_vec(&serde_json::json!({
            "code": code.as_str(),
            "code_verifier": exchange.verifier.as_str(),
            "code_challenge_method": "S256",
        }))
        .map_err(|_| KeySignInError::Malformed)?;
        let mut response = exchange
            .client
            .post(&exchange.url)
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
            .map_err(|_| KeySignInError::Interrupted)?
        {
            if chunk.len() > ANSWER_CAP.saturating_sub(answer.len()) {
                return Err(KeySignInError::Malformed);
            }
            answer.extend_from_slice(&chunk);
        }
        let issued: Issued =
            serde_json::from_slice(&answer).map_err(|_| KeySignInError::Malformed)?;
        if issued.key.is_empty() {
            return Err(KeySignInError::Malformed);
        }
        VaultSecret::api_key(issued.key).map_err(|_| KeySignInError::Malformed)
    }
}

#[cfg(test)]
mod tests;
