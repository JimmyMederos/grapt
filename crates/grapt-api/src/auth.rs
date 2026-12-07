//! Authentication and the composed seat trust boundary.
//!
//! Public principal and credential types live in `crate::principal` and are
//! re-exported here alongside [`SeatTrustBoundary`], which composes credential
//! verification with [`SeatPrincipalDirectory`] resolution.

use crate::auth_basic::BasicAuthVerifier;

use crate::directory::SeatPrincipalDirectory;
use crate::error::ApiRefusal;
pub(crate) use crate::principal::CredentialAdapter;
pub use crate::principal::{
    AuthenticatedSeatPrincipal, AuthenticationPolicyVersion, PresentedCredential, SubjectId,
    SubjectReceipt, VerifiedSubject, MAX_SUBJECT_ID_BYTES,
};

/// The composed trust boundary: verify a credential, then resolve the verified
/// subject against the server-owned directory.
///
/// This is the production entry point, and composing the two steps in one owner
/// is what makes the trust flow in the module note a sequence rather than a
/// suggestion. A caller cannot hold the directory and skip the adapter, because
/// [`SeatPrincipalDirectory::resolve`] takes a [`VerifiedSubject`] it has no
/// way to obtain.
#[derive(Debug)]
pub struct SeatTrustBoundary {
    adapter: CredentialAdapter,
    directory: SeatPrincipalDirectory,
}

impl SeatTrustBoundary {
    pub fn new(policy: AuthenticationPolicyVersion, directory: SeatPrincipalDirectory) -> Self {
        Self {
            adapter: CredentialAdapter::new(policy),
            directory,
        }
    }

    /// Compose the boundary around exactly one externally owned Basic verifier.
    ///
    /// The verifier may decide whether presented material is valid, but it can
    /// never mint a [`VerifiedSubject`] or bypass this directory: its sole
    /// output is an address consumed by the private adapter below.
    pub fn with_injected_basic_verifier(
        policy: AuthenticationPolicyVersion,
        directory: SeatPrincipalDirectory,
        verifier: BasicAuthVerifier,
    ) -> Self {
        Self {
            adapter: CredentialAdapter::injected_basic(policy, verifier),
            directory,
        }
    }

    /// The server-owned directory, for generation currency checks.
    #[cfg(test)]
    pub(crate) fn directory(&self) -> &SeatPrincipalDirectory {
        &self.directory
    }

    /// Revoke a subject's mapping, advancing the directory generation.
    #[cfg(test)]
    pub(crate) fn revoke(&mut self, subject: &SubjectId) -> Result<(), ApiRefusal> {
        self.directory.revoke(subject)
    }

    /// Verify, then resolve, then mint. Every step can refuse, and a refusal at
    /// any step means no principal exists at all — there is no partially
    /// authenticated state for a later check to be lenient about.
    pub fn authenticate(
        &self,
        presented: &PresentedCredential,
    ) -> Result<AuthenticatedSeatPrincipal, ApiRefusal> {
        let verified = self.adapter.verify(presented)?;
        self.directory.resolve(verified)
    }

    /// The same composition the `#[cfg(test)]` fixture route drives, so the
    /// witnesses exercise `resolve` through the real owner rather than reaching
    /// past it.
    #[cfg(test)]
    pub(crate) fn authenticate_fixture(
        &self,
        subject: SubjectId,
    ) -> Result<AuthenticatedSeatPrincipal, ApiRefusal> {
        let verified = self.adapter.verify_fixture(subject);
        self.directory.resolve(verified)
    }
}
