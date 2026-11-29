//! The opaque injected credential capability.
//!
//! Law: `SECODE_RUST_PROVIDER_STREAM_RUNTIME_CONTRACT_2026-08-08.md`.
//! The boundary is an opaque injected credential capability only: no credential
//! storage or authority conversion.
//!
//! # What "opaque injected capability" means here, mechanically
//!
//! **Injected.** There is no constructor that reads a file, an environment
//! variable, a keychain or a credential store. The only way a secret enters
//! this crate is an explicit injection, called by the credential owner
//! that already holds the material. This crate therefore cannot be the thing
//! that leaks a store, because it cannot open one.
//!
//! **Opaque.** [`ProviderCredential`] and [`CredentialLease`] derive nothing:
//!
//! - no `Clone`, because a clonable capability is a reusable admission ticket
//!   and the whole point of a per-attempt lease is that it is not;
//! - no `Debug`, because a formatter over a credential is a read channel —
//!   `Secret<T>` already redacts, so the absent formatter is a second guard
//!   rather than the only one;
//! - no `PartialEq`/`Eq`/`Hash`, because each is an offline equality oracle
//!   over secret material (amendment §8.4: "There is no public raw SHA-256
//!   secret fingerprint or other stable offline equality oracle");
//! - no `Serialize`, because a serialized capability is a leaked one.
//!
//! "Same credential?" is answered by [`CredentialLease::credential_version`],
//! never by the material. Header material is read only by private placement.
//! Request-authentication material remains behind the injected credential owner;
//! this crate receives only the authenticated request.
//!
//! **No authority conversion.** Holding this capability proves the caller was
//! given a credential. It does not decide which model, route or account the
//! attempt may use: that is the issuance the carrier checks
//! ([`crate::authority::ProviderAttemptCarrier`]'s `bind`, which is
//! crate-private for the reason recorded there), and a lease is one of the
//! coordinates checked *against* it, never a substitute for it. There is
//! deliberately no method here that returns a scope, a permission, a capability
//! set, or anything else a caller could treat as authorization.
//!
//! # Placement is closed, and belongs to the route
//!
//! Native Messages uses a closed API-key or bearer mode with the required
//! `anthropic-version` header. Bearer Messages additionally retains its complete
//! destination base on the credential. OpenAI-shaped routes use bearer tokens;
//! a configuration value cannot name an arbitrary authentication header.

mod contract;
mod material;
pub use contract::{CredentialError, CredentialPlacement, CredentialUseAuthority};
pub use material::{CredentialLease, ProviderCredential};
mod request_auth;
pub use request_auth::{RequestAuthenticationFuture, RequestAuthenticator};
mod destination;
mod messages;
pub use messages::{messages_placement, MessagesAuthMode};
mod renewal;
pub use renewal::{
    CredentialOwner, CredentialRenewalFuture, CredentialRenewalRefusal, CredentialRevision,
    CurrentCredential,
};

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::{AccountId, CredentialVersion, Secret};

    fn account() -> AccountId {
        match AccountId::new("acct-1") {
            Some(account) => account,
            None => panic!("test account"),
        }
    }

    fn version() -> CredentialVersion {
        match CredentialVersion::new("v1") {
            Some(version) => version,
            None => panic!("test credential version"),
        }
    }

    fn inject(secret: &str) -> Result<ProviderCredential, CredentialError> {
        ProviderCredential::inject(
            account(),
            version(),
            CredentialPlacement::BearerAuthorization,
            Secret::new(secret.to_owned()),
        )
    }

    #[test]
    fn an_empty_secret_is_refused_at_injection() {
        assert_eq!(inject("").err(), Some(CredentialError::SecretEmpty));
    }

    #[test]
    fn a_control_byte_is_refused_at_injection_not_at_send() {
        // A newline in a header value is the classic header-injection shape.
        // Refusing at injection means the failure is a configuration defect
        // with a name, not an opaque client error at the moment bytes leave.
        assert_eq!(
            inject("sk-live\nx-evil: 1").err(),
            Some(CredentialError::SecretNotHeaderSafe)
        );
        assert_eq!(
            inject("sk-live\r\nhost: evil").err(),
            Some(CredentialError::SecretNotHeaderSafe)
        );
        assert_eq!(
            inject("sk\u{7f}live").err(),
            Some(CredentialError::SecretNotHeaderSafe)
        );
    }

    #[test]
    fn an_ordinary_secret_injects_and_leases() {
        let credential = match inject("sk-test-abc123") {
            Ok(credential) => credential,
            Err(error) => panic!("ordinary secret refused: {error}"),
        };
        assert_eq!(credential.account().as_str(), "acct-1");
        assert_eq!(credential.credential_version().as_str(), "v1");
        assert_eq!(
            credential.placement(),
            CredentialPlacement::BearerAuthorization
        );

        let lease = match credential.lease() {
            Ok(lease) => lease,
            Err(error) => panic!("lease refused: {error}"),
        };
        // The lease carries the SAME coordinates: the carrier compares these
        // against the issuance, so a lease that renamed them would make the
        // account and credential-version checks compare a value with itself.
        assert_eq!(lease.account().as_str(), "acct-1");
        assert_eq!(lease.credential_version().as_str(), "v1");
        assert_eq!(lease.placement(), CredentialPlacement::BearerAuthorization);
    }

    #[test]
    fn the_placement_travels_with_the_capability_and_is_not_chosen_later() {
        let credential = match ProviderCredential::inject(
            account(),
            version(),
            CredentialPlacement::AnthropicApiKey,
            Secret::new("sk-ant-test".to_owned()),
        ) {
            Ok(credential) => credential,
            Err(error) => panic!("anthropic secret refused: {error}"),
        };
        let lease = match credential.lease() {
            Ok(lease) => lease,
            Err(error) => panic!("lease refused: {error}"),
        };
        // There is no setter. A route cannot re-place a credential it was
        // handed, so an Anthropic key cannot be sent as a bearer token by a
        // caller that picked the wrong adapter — the capability decides.
        assert_eq!(lease.placement(), CredentialPlacement::AnthropicApiKey);
    }
}
