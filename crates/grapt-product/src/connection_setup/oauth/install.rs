//! Synchronous OAuth connection install and generation publication.
use super::*;
use crate::connection_setup::install::PublishGenerationError;
use grapt_connections::setup::install::{
    apply_oauth_connection, OauthConnectionInput, OauthRecordError, PreparedOauthInstall,
};

#[derive(Debug, thiserror::Error)]
pub(super) enum OauthInstallError {
    #[error("profile protection is unavailable")]
    ProtectionUnavailable,
    #[error("connections are being changed; retry shortly")]
    Busy,
    #[error("connections changed during sign-in; try again")]
    ConnectionsChanged,
    #[error("connection metadata must be initialized before connecting")]
    MetadataNotInitialized,
    #[error("connection identity is unavailable")]
    IdentityUnavailable,
    #[error("{0}")]
    Record(#[from] OauthRecordError),
    #[error("{0}")]
    Store(#[from] std::io::Error),
    #[error("{0}")]
    Publish(#[from] PublishGenerationError),
}

pub(super) struct OauthInstallRequest<'a> {
    pub(super) before: Option<Connections>,
    pub(super) target: Option<DtoString>,
    pub(super) label: String,
    pub(super) issuer: &'a str,
    pub(super) backend: &'a str,
    pub(super) tokens: chatgpt::Tokens,
    pub(super) raw_listing: &'a [u8],
}

impl ConnectionSetup {
    pub(super) fn install_oauth(
        &self,
        OauthInstallRequest {
            before,
            target,
            label,
            issuer,
            backend,
            tokens,
            raw_listing,
        }: OauthInstallRequest<'_>,
    ) -> Result<(), OauthInstallError> {
        let _protection = grapt_login::profile_security::ProtectionBatch::begin()
            .map_err(|_| OauthInstallError::ProtectionUnavailable)?;
        let _mutation = self
            .mutation
            .try_lock()
            .map_err(|_| OauthInstallError::Busy)?;
        let mut store = Store::open(&self.root)?;
        let current = store.load()?;
        if current != before {
            return Err(OauthInstallError::ConnectionsChanged);
        }
        let mut records = current
            .clone()
            .ok_or(OauthInstallError::MetadataNotInitialized)?;
        let now = grapt_store::SystemClock.now();
        let ids =
            grapt_store::OsRandomIds::seed().map_err(|_| OauthInstallError::IdentityUnavailable)?;
        let PreparedOauthInstall {
            id,
            binding,
            listing,
            secret,
        } = apply_oauth_connection(
            &mut records,
            OauthConnectionInput {
                target: target.map(DtoString::into_string),
                label,
                issuer,
                backend,
                tokens,
                raw_listing,
                now_ms: now.as_millis(),
            },
            &ids,
        )?;
        let approval = grapt_platform::profile_configuration::ConnectionChange::prepare(
            &self.root,
            current.as_ref(),
            &records,
        )?;
        let (prepared, commit) = store.install_oauth_with(
            &records,
            &id,
            secret,
            &binding,
            issuer,
            &listing,
            now,
            || self.prepare_generation(&records),
        )?;
        self.publish_generation(prepared, approval, commit)?;
        // The new sign-in is published and live. Date it only now, still
        // under the store lock: a conversation that began before, or in this
        // same millisecond, may have begun under the previous sign-in. Without
        // a record no model of this connection recovers, so a failure here
        // never fails the sign-in.
        if let Err(error) = store.record_sign_in(&id, grapt_store::SystemClock.now()) {
            crate::diagnostics::report(format!(
                "the new ChatGPT sign-in was not recorded; retired models will not be replaced: {}",
                grapt_login::profile_security::failure_diagnostic(&error)
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &[u8] = br#"{"models":[{"slug":"gpt-5.6","context_window":272000,"supported_reasoning_levels":[]}]}"#;

    /// An in-app sign-in is dated only once it is published: never before
    /// the connection metadata naming it was written, so a conversation that
    /// began while it was being prepared is never dated after it.
    #[test]
    fn an_in_app_sign_in_is_dated_after_its_publication() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        grapt_login::profile_security::isolate_test_keystore()?;
        crate::connection_setup::first_use::initialize_empty_profile(&root)?;
        let capacity = std::num::NonZeroUsize::new(1).ok_or("capacity")?;
        let limits = crate::providers::limits::ProductionProviderLimits {
            connect: std::time::Duration::from_secs(1),
            response_head: std::time::Duration::from_secs(1),
            active_attempts: capacity,
            child_attempts: capacity,
        };
        let (owner, _driver) =
            ConnectionSetup::administration(&root, crate::application::event_hub()?, limits, false);
        let before = Store::read_snapshot(&root)?;
        let base = "http://127.0.0.1:9";
        let started = grapt_store::SystemClock.now().as_millis();
        owner
            .install_oauth(OauthInstallRequest {
                before,
                target: None,
                label: "ChatGPT".into(),
                issuer: base,
                backend: base,
                tokens: chatgpt::Tokens {
                    access: "fixture-access".into(),
                    refresh: "fixture-refresh".into(),
                    expires_at: grapt_types::Timestamp::from_millis(i64::MAX),
                    account: "account-a".into(),
                },
                raw_listing: LISTING,
            })
            .map_err(|error| error.to_string())?;
        let records = Store::read_snapshot(&root)?.ok_or("records")?;
        let connection = records.connections.first().ok_or("connection")?;
        let recorded = grapt_connections::store::SignIns::read(&root)
            .current(
                &connection.id,
                &connection.account,
                &connection.credential_version,
            )
            .ok_or("the sign-in was not recorded")?;
        assert!(recorded.retired.is_empty());
        // The metadata's own write time is a coarse wall-clock reading taken
        // before its rename: the record is read after it, never before.
        let published = std::fs::metadata(root.join(grapt_connections::store::FILE))?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis();
        assert!(i128::from(recorded.signed_in_at_ms) >= i128::try_from(published)?);
        assert!(recorded.signed_in_at_ms >= started);
        Ok(())
    }
}
