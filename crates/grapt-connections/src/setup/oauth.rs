//! In-app browser and device OAuth attempt tracking and challenge flows.

pub mod attempts;
pub mod challenge;

use attempts::Attempt;
use grapt_login::chatgpt;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard,
};
use std::time::Duration;

pub const ATTEMPT_LIMIT: usize = 32;
pub const LIFETIME_MS: i64 = 15 * 60 * 1000;
pub const CHATGPT_FAILURE: &str = "ChatGPT sign-in could not finish; try again";

/// How long the OpenRouter exchange and the key's check may take once the code
/// is being exchanged.
pub const OPENROUTER_FINISH_WITHIN: Duration = Duration::from_secs(150);
/// How much of an OpenRouter attempt's lifetime is kept back from waiting for
/// approval: the finish, and the install after it.
pub const OPENROUTER_APPROVAL_MARGIN_MS: i64 = 3 * 60 * 1000;

#[derive(Debug, thiserror::Error)]
pub enum OAuthChallengeError {
    #[error("secure sign-in state is unavailable")]
    EntropyUnavailable,
    #[error("browser sign-in could not start; complete or cancel another attempt")]
    BrowserStartFailed,
    #[error("provider authorization failed")]
    AuthorizationFailed,
}

#[derive(Debug, Default)]
pub struct AttemptRegistry {
    pub(super) attempts: Mutex<Vec<Arc<Attempt>>>,
    starting: AtomicBool,
}

#[derive(Debug)]
pub struct StartingGuard(Arc<AttemptRegistry>);

impl Drop for StartingGuard {
    fn drop(&mut self) {
        self.0.starting.store(false, Ordering::Release);
    }
}

impl AttemptRegistry {
    pub fn try_begin_start(self: &Arc<Self>) -> Option<StartingGuard> {
        self.starting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| StartingGuard(Arc::clone(self)))
    }

    pub fn expire_and_check_capacity(&self, now_ms: i64) -> bool {
        let mut attempts = lock(&self.attempts);
        attempts.retain(|attempt| !attempt.expire(now_ms));
        attempts.len() < ATTEMPT_LIMIT
    }

    pub fn push(&self, attempt: Arc<Attempt>) {
        lock(&self.attempts).push(attempt);
    }

    pub fn remove(&self, id: &str) {
        lock(&self.attempts).retain(|held| held.id != id);
    }
}

pub(super) fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    match value.lock() {
        Ok(value) => value,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl std::fmt::Debug for ChatGptEndpoints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatGptEndpoints")
            .field("issuer", &self.issuer)
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

pub struct ChatGptEndpoints {
    issuer: String,
    backend: String,
    client: chatgpt::SignInClient,
}

impl ChatGptEndpoints {
    #[cfg(feature = "loopback-testkit")]
    pub fn new(issuer: String, backend: String, client: chatgpt::SignInClient) -> Self {
        Self {
            issuer,
            backend,
            client,
        }
    }

    pub fn production() -> Result<Self, chatgpt::SignInError> {
        Ok(Self {
            issuer: chatgpt::ISSUER.into(),
            backend: chatgpt::CODEX_BACKEND.into(),
            client: chatgpt::production_client()?,
        })
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    pub fn backend(&self) -> &str {
        &self.backend
    }

    pub fn client(&self) -> &chatgpt::SignInClient {
        &self.client
    }
}

/// A failure after the OpenRouter code exchange began, naming the key it may leave.
pub fn openrouter_unused_key(reason: &str, issued: &str) -> String {
    format!(
        "{}. OpenRouter {issued} a key labelled Grapt that is not in use; \
         delete it from your OpenRouter API keys, then sign in again",
        reason.trim_end_matches('.')
    )
}
