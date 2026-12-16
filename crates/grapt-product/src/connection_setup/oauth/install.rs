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
        Ok(())
    }
}
