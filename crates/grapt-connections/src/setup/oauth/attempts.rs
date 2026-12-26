//! An attempt can be cancelled until it takes the synchronous commit boundary.

use super::{lock, AttemptRegistry, CHATGPT_FAILURE};
use grapt_login::{chatgpt::SignInError, openrouter::KeySignInError};
use grapt_types::SeatRecipientId;
use serde_json::json;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy)]
pub enum State {
    Pending,
    Finishing,
    Complete,
    Failed,
    Expired,
    Cancelled,
}

impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt")
            .field("id", &self.id)
            .field("integration", &self.integration)
            .finish_non_exhaustive()
    }
}

pub struct Attempt {
    pub id: String,
    integration: String,
    pub user_code: Option<String>,
    /// Why a failed attempt failed, as the person who started it reads it.
    failure: Mutex<String>,
    recipient: SeatRecipientId,
    created: i64,
    expires: i64,
    state: Mutex<State>,
    abort: Mutex<Option<tokio::task::AbortHandle>>,
}

impl Attempt {
    pub fn new(
        id: String,
        integration: String,
        recipient: SeatRecipientId,
        created: i64,
        expires: i64,
    ) -> Self {
        Self {
            id,
            integration,
            user_code: None,
            failure: Mutex::new(String::new()),
            recipient,
            created,
            expires,
            state: Mutex::new(State::Pending),
            abort: Mutex::new(None),
        }
    }

    pub fn attach(&self, abort: tokio::task::AbortHandle) {
        let state = lock(&self.state);
        if matches!(*state, State::Cancelled | State::Expired) {
            abort.abort();
        }
        *lock(&self.abort) = Some(abort);
    }

    pub fn expire(&self, now: i64) -> bool {
        let mut state = lock(&self.state);
        if now < self.expires || matches!(*state, State::Finishing) {
            return false;
        }
        if matches!(*state, State::Pending) {
            *state = State::Expired;
            if let Some(abort) = lock(&self.abort).as_ref() {
                abort.abort();
            }
        }
        true
    }

    pub fn begin_commit(&self, now: i64) -> bool {
        let mut state = lock(&self.state);
        if !matches!(*state, State::Pending) {
            return false;
        }
        if now >= self.expires {
            *state = State::Expired;
            return false;
        }
        *state = State::Finishing;
        true
    }

    pub fn complete(&self) {
        *lock(&self.state) = State::Complete;
    }

    pub fn fail(&self, reason: impl Into<String>) {
        let mut state = lock(&self.state);
        if matches!(*state, State::Pending | State::Finishing) {
            *lock(&self.failure) = reason.into();
            *state = State::Failed;
        }
    }

    /// End an attempt ChatGPT did not sign in. One nobody approved in time has
    /// expired, which each client explains with its own way to start again.
    pub fn fail_chatgpt(&self, error: &SignInError) {
        match error {
            SignInError::TimedOut => self.expire_unapproved(),
            SignInError::Request(_)
            | SignInError::Refused { .. }
            | SignInError::Malformed(_)
            | SignInError::AccountChanged
            | SignInError::ProfileChanged
            | SignInError::Expired(_)
            | SignInError::Unfinished
            | SignInError::Store(_)
            | SignInError::Unreadable { .. }
            | SignInError::Damaged(..) => self.fail(CHATGPT_FAILURE),
        }
    }

    /// As [`Self::fail_chatgpt`], for an approval OpenRouter did not give.
    pub fn fail_openrouter(&self, error: KeySignInError) {
        match error {
            KeySignInError::TimedOut => self.expire_unapproved(),
            KeySignInError::Unavailable
            | KeySignInError::Declined
            | KeySignInError::Unreachable
            | KeySignInError::Refused(_)
            | KeySignInError::Failed(_)
            | KeySignInError::Malformed
            | KeySignInError::Interrupted => self.fail(error.to_string()),
        }
    }

    fn expire_unapproved(&self) {
        let mut state = lock(&self.state);
        if matches!(*state, State::Pending) {
            *state = State::Expired;
        }
    }

    pub fn cancel(&self) -> bool {
        let mut state = lock(&self.state);
        if !matches!(*state, State::Pending) {
            return false;
        }
        *state = State::Cancelled;
        if let Some(abort) = lock(&self.abort).as_ref() {
            abort.abort();
        }
        true
    }

    pub fn active_user_code(&self) -> Option<&str> {
        if matches!(*lock(&self.state), State::Pending | State::Finishing) {
            self.user_code.as_deref()
        } else {
            None
        }
    }

    pub fn is_active_or_complete(&self) -> bool {
        matches!(
            *lock(&self.state),
            State::Pending | State::Finishing | State::Complete
        )
    }

    pub fn public(&self) -> serde_json::Value {
        let state = lock(&self.state);
        let status = match *state {
            State::Pending | State::Finishing => "pending",
            State::Complete => "complete",
            State::Failed => "failed",
            State::Expired | State::Cancelled => "expired",
        };
        let mut result =
            json!({"status":status,"time":{"created":self.created,"expires":self.expires}});
        if matches!(*state, State::Failed) {
            result["message"] = lock(&self.failure).as_str().into();
        }
        result
    }
}

impl AttemptRegistry {
    pub fn find(
        &self,
        recipient: &SeatRecipientId,
        integration: &str,
        id: &str,
    ) -> Result<Arc<Attempt>, &'static str> {
        lock(&self.attempts)
            .iter()
            .find(|attempt| {
                attempt.id == id
                    && attempt.integration == integration
                    && &attempt.recipient == recipient
            })
            .cloned()
            .ok_or("OAuth attempt not found")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_terminal_or_persisting_attempts_preserves_their_result(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let make = || -> Result<Attempt, Box<dyn std::error::Error>> {
            Ok(Attempt::new(
                "oauth-fixture".to_owned(),
                "openai".to_owned(),
                SeatRecipientId::try_new("seat_fixture")?,
                0,
                10,
            ))
        };
        let pending = make()?;
        assert!(pending.cancel());
        assert!(!pending.cancel());
        assert!(!pending.begin_commit(1));
        let committing = make()?;
        assert!(committing.begin_commit(1));
        assert!(!committing.cancel());
        assert_eq!(committing.public()["status"], "pending");
        committing.complete();
        assert!(!committing.cancel());
        committing.expire(20);
        assert_eq!(committing.public()["status"], "complete");
        let failed = make()?;
        failed.fail("sign-in could not finish");
        assert!(!failed.cancel());
        assert_eq!(failed.public()["status"], "failed");
        assert_eq!(failed.public()["message"], "sign-in could not finish");
        let expired = make()?;
        expired.expire(20);
        assert!(!expired.cancel());
        assert_eq!(expired.public()["status"], "expired");
        // The issuer's code runs out shortly before the attempt itself does.
        let unapproved = make()?;
        unapproved.fail_chatgpt(&SignInError::TimedOut);
        assert_eq!(unapproved.public()["status"], "expired");
        let unapproved = make()?;
        unapproved.fail_openrouter(KeySignInError::TimedOut);
        assert_eq!(unapproved.public()["status"], "expired");
        let declined = make()?;
        declined.fail_openrouter(KeySignInError::Declined);
        assert_eq!(
            declined.public()["message"],
            KeySignInError::Declined.to_string()
        );
        let unreachable = make()?;
        unreachable.fail_chatgpt(&SignInError::Request("private detail"));
        assert_eq!(unreachable.public()["status"], "failed");
        assert_eq!(unreachable.public()["message"], CHATGPT_FAILURE);
        Ok(())
    }
}
