//! OpenRouter's browser sign-in yields an ordinary API key, so the key is
//! checked and installed exactly as an entered OpenRouter key would be.
use super::*;
use grapt_login::openrouter::BrowserKeySignIn;

/// How much of an attempt's lifetime is kept back from waiting for approval,
/// so an approval near the end still begins its exchange before expiry.
const APPROVAL_MARGIN_MS: i64 = 60 * 1000;

/// Open the authorization's callback with fresh PKCE and nonce entropy.
pub(super) async fn start() -> Result<BrowserKeySignIn, InvalidRequestErrorDto> {
    let verifier = grapt_store::OsEntropy::draw_256()
        .map_err(|_| invalid("secure sign-in state is unavailable"))?;
    let nonce = grapt_store::OsEntropy::draw_256()
        .map_err(|_| invalid("secure sign-in state is unavailable"))?;
    BrowserKeySignIn::listen(verifier, nonce)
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
        let allowance = std::time::Duration::from_millis((LIFETIME_MS - APPROVAL_MARGIN_MS) as u64);
        let approved = match flow.approved(allowance).await {
            Ok(approved) => approved,
            Err(error) => return attempt.fail(error.to_string()),
        };
        // Once the code is exchanged OpenRouter may hold a key for this
        // sign-in, so the attempt can no longer be cancelled or expire, and
        // every outcome past here names any key left behind. Before this,
        // the unexchanged code is all there is.
        if !attempt.begin_commit(grapt_store::SystemClock.now().as_millis()) {
            return;
        }
        let secret = match approved.exchange().await {
            Ok(secret) => secret,
            Err(error) if error.may_have_issued_key() => {
                return attempt.fail(unused_key(&error.to_string(), "may have issued"))
            }
            Err(error) => return attempt.fail(error.to_string()),
        };
        let installed = match self
            .verify_obtained_key("openrouter", secret, label, target)
            .await
        {
            Ok(verified) => self.install_verified(verified).await,
            Err(refusal) => Err(refusal),
        };
        match installed {
            Ok(()) => attempt.complete(),
            Err(refusal) => attempt.fail(unused_key(&message(&refusal), "issued")),
        }
    }
}

/// A refusal's message as the person who started the sign-in reads it.
fn message(refusal: &InvalidRequestErrorDto) -> String {
    serde_json::to_value(refusal)
        .ok()
        .and_then(|value| value["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "OpenRouter sign-in could not finish".into())
}

/// A failure after the code exchange began, naming the key it may leave.
fn unused_key(reason: &str, issued: &str) -> String {
    format!(
        "{}. OpenRouter {issued} a key labelled Grapt that is not in use; \
         delete it from your OpenRouter API keys, then sign in again",
        reason.trim_end_matches('.')
    )
}
