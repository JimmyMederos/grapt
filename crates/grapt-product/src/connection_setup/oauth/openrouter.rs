//! OpenRouter's browser sign-in yields an ordinary API key, so the key is
//! checked and installed exactly as an entered OpenRouter key would be.
use super::*;
use grapt_login::openrouter::BrowserKeySignIn;

/// How long the exchange and the key's check may take once the code is
/// being exchanged. Each is bounded on its own; this bounds them together.
const FINISH_WITHIN: std::time::Duration = std::time::Duration::from_secs(150);
/// How much of an attempt's lifetime is kept back from waiting for approval:
/// the finish, and the install after it. An approval near the end then still
/// finishes, with its outcome readable, before the attempt expires.
const APPROVAL_MARGIN_MS: i64 = 3 * 60 * 1000;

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
        let deadline = tokio::time::Instant::now() + FINISH_WITHIN;
        let secret = match tokio::time::timeout_at(deadline, approved.exchange()).await {
            Ok(Ok(secret)) => secret,
            Ok(Err(error)) if error.may_have_issued_key() => {
                return attempt.fail(unused_key(&error.to_string(), "may have issued"))
            }
            Ok(Err(error)) => return attempt.fail(error.to_string()),
            Err(_) => {
                let reason = "OpenRouter did not finish the code exchange in time";
                return attempt.fail(unused_key(reason, "may have issued"));
            }
        };
        let checked = self.verify_obtained_key("openrouter", secret, label, target);
        let installed = match tokio::time::timeout_at(deadline, checked).await {
            Ok(Ok(verified)) => self
                .install_verified(verified)
                .await
                .map_err(|refusal| message(&refusal)),
            Ok(Err(refusal)) => Err(message(&refusal)),
            Err(_) => Err("the issued key could not be checked in time".into()),
        };
        match installed {
            Ok(()) => attempt.complete(),
            Err(reason) => attempt.fail(unused_key(&reason, "issued")),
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
