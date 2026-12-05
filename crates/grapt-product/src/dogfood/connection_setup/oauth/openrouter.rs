//! OpenRouter's browser sign-in yields an ordinary API key, so the key is
//! checked and installed exactly as an entered OpenRouter key would be.
use super::*;
use grapt_login::openrouter::BrowserKeySignIn;

/// Open the authorization's callback with fresh PKCE and state entropy.
pub(super) async fn start() -> Result<BrowserKeySignIn, InvalidRequestErrorDto> {
    let verifier = grapt_store::OsEntropy::draw_256()
        .map_err(|_| invalid("secure sign-in state is unavailable"))?;
    let state = grapt_store::OsEntropy::draw_256()
        .map_err(|_| invalid("secure sign-in state is unavailable"))?;
    BrowserKeySignIn::listen(verifier, state)
        .await
        .map_err(invalid)
}

impl ConnectionSetup {
    pub(super) async fn finish_openrouter(
        &self,
        attempt: Arc<Attempt>,
        flow: BrowserKeySignIn,
        label: String,
        target: Option<DtoString>,
    ) {
        let lifetime = std::time::Duration::from_millis(LIFETIME_MS as u64);
        let secret = match tokio::time::timeout(lifetime, flow.wait()).await {
            Ok(Ok(secret)) => secret,
            Ok(Err(error)) => return attempt.fail(error.to_string()),
            Err(_) => {
                attempt.expire(grapt_store::SystemClock.now().as_millis());
                return attempt.fail(grapt_login::openrouter::KeySignInError::TimedOut.to_string());
            }
        };
        if !attempt.begin_commit(grapt_store::SystemClock.now().as_millis()) {
            return;
        }
        match self
            .connect_obtained_key("openrouter", secret, label, target)
            .await
        {
            Ok(()) => attempt.complete(),
            Err(refusal) => attempt.fail(
                serde_json::to_value(&refusal)
                    .ok()
                    .and_then(|value| value["message"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| "OpenRouter sign-in could not finish; try again".into()),
            ),
        }
    }
}
