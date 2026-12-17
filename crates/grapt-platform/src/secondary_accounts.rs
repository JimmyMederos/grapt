//! The additional configured accounts, each either bound or named as unbound.
//!
//! The primary account decides whether Grapt can start at all, so its
//! credential failures always refuse. An additional account is optional
//! capacity: when its credential is simply not there to use (signed out,
//! missing, unreadable, its keystore unavailable) Grapt starts without it and
//! says so. A credential that was altered, is malformed, was substituted, or
//! does not match its grant still refuses the whole start, for every account.
use std::path::Path;

use grapt_types::ProviderId;

use crate::{
    CredentialAuthority, CredentialCustody, CredentialRefusal, PlatformRefusal, PublishedConfig,
};

/// Every additional configured account, in configuration order: a held
/// custody for each account whose credential loaded, and the reason for each
/// that did not. No provider appears in both lists.
#[derive(Default)]
pub struct SecondaryAccounts {
    bound: Vec<(ProviderId, CredentialAuthority)>,
    unbound: Vec<UnboundAccount>,
}

impl std::fmt::Debug for SecondaryAccounts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bound: Vec<&str> = self.bound.iter().map(|(id, _)| id.as_str()).collect();
        formatter
            .debug_struct("SecondaryAccounts")
            .field("bound", &bound)
            .field("unbound", &self.unbound)
            .finish()
    }
}

/// An additional account Grapt started without, and why.
#[derive(Debug)]
pub struct UnboundAccount {
    provider: ProviderId,
    cause: CredentialRefusal,
}

impl UnboundAccount {
    pub fn provider(&self) -> &ProviderId {
        &self.provider
    }
}

impl std::fmt::Display for UnboundAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the {} connection is not available ({}); Grapt started without it. \
             Sign in to it again with grapt login, or remove it with grapt logout \
             and drop it from fallback_chain in grapt.jsonc; grapt auth status \
             shows its state",
            self.provider.as_str(),
            self.cause,
        )
    }
}

impl SecondaryAccounts {
    /// Bind one held custody per ADDITIONAL configured account.
    ///
    /// Each is loaded against a target issued for its OWN provider, because a
    /// credential is released only after a live catalog-issued target agrees
    /// with every grant coordinate. Binding a second account with the
    /// primary's target would be precisely the cross-account substitution that
    /// check exists to stop.
    pub(crate) fn bind(
        service_root: &Path,
        config: &PublishedConfig,
    ) -> Result<Self, PlatformRefusal> {
        let primary = config.credentials().provider().clone();
        let mut accounts = Self::default();
        for provider in config.configured_providers() {
            if provider == primary {
                continue;
            }
            let Some(grant) = config.credentials_for(&provider) else {
                continue;
            };
            let issuance = config.issue_target_for(&provider)?;
            match CredentialCustody::load(service_root, grant, issuance) {
                Ok(custody) => accounts.bound.push((provider, custody)),
                Err(cause) if is_unavailable(&cause) => {
                    accounts.unbound.push(UnboundAccount { provider, cause });
                }
                Err(cause) => return Err(cause.into()),
            }
        }
        Ok(accounts)
    }

    /// Startup renewal may precede a login or an in-place repair. Only the
    /// matching grant can inherit an observation, and only while still expired.
    pub fn reconcile_expiry(
        &self,
        provider: &ProviderId,
        account: &grapt_types::AccountId,
        version: &grapt_types::CredentialVersion,
        observed_at: grapt_types::Timestamp,
    ) -> Result<(), grapt_login::chatgpt::SignInError> {
        if let Some((_, credential)) = self.bound.iter().find(|(id, _)| id == provider) {
            credential.reconcile_expiry(account, version, observed_at)?;
        }
        Ok(())
    }

    /// Unbound accounts remain unavailable until the next publication.
    /// Bound accounts share their status with their own live credential owner.
    pub fn availability(
        &self,
    ) -> std::collections::BTreeMap<ProviderId, std::sync::Arc<std::sync::atomic::AtomicBool>> {
        self.bound
            .iter()
            .map(|(id, credential)| (id.clone(), credential.expiry_flag()))
            .chain(self.unbound.iter().map(|account| {
                (
                    account.provider.clone(),
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                )
            }))
            .collect()
    }

    /// The held custodies, and the accounts Grapt started without.
    pub fn into_parts(self) -> (Vec<(ProviderId, CredentialAuthority)>, Vec<UnboundAccount>) {
        (self.bound, self.unbound)
    }

    pub(crate) fn disable_renewal(&mut self) {
        for (_, credential) in &mut self.bound {
            credential.disable_renewal();
        }
    }

    /// Every held custody settles. One that outlived the platform would be a
    /// capability with no owner.
    pub(crate) fn settle(self) {
        for (_, held) in self.bound {
            drop(held.settle());
        }
    }
}

/// Whether the credential is only not there to use, as opposed to a source or
/// grant that disagrees with what was configured. Only the former may leave
/// an additional account unbound.
fn is_unavailable(cause: &CredentialRefusal) -> bool {
    match cause {
        CredentialRefusal::Absent
        | CredentialRefusal::EnvironmentAbsent { .. }
        | CredentialRefusal::Empty
        | CredentialRefusal::Encoding
        | CredentialRefusal::Metadata(_)
        | CredentialRefusal::Read(_)
        | CredentialRefusal::TooLarge { .. }
        | CredentialRefusal::GoogleAdc(_) => true,
        CredentialRefusal::Vault(error) => error.is_only_unavailable(),
        CredentialRefusal::RootNotAbsolute
        | CredentialRefusal::RootMetadata(_)
        | CredentialRefusal::RootNotDirectory
        | CredentialRefusal::RootLinked
        | CredentialRefusal::RootResolve(_)
        | CredentialRefusal::RootChanged
        | CredentialRefusal::NotAFile
        | CredentialRefusal::SourceLinked
        | CredentialRefusal::SourceEscaped
        | CredentialRefusal::SourceChanged
        | CredentialRefusal::GrantPlacementMismatch
        | CredentialRefusal::GrantStorageMismatch
        | CredentialRefusal::RecordMismatch
        | CredentialRefusal::ProviderMismatch
        | CredentialRefusal::ProtocolMismatch
        | CredentialRefusal::RouteMismatch
        | CredentialRefusal::AccountMismatch
        | CredentialRefusal::VersionMismatch
        | CredentialRefusal::PlacementMismatch
        | CredentialRefusal::StaleCapability { .. }
        | CredentialRefusal::ForeignIssuance
        | CredentialRefusal::RenewalExhausted
        | CredentialRefusal::RenewalDisabled
        | CredentialRefusal::Capability(_) => false,
    }
}
