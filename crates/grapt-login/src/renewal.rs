//! Per-grant renewal policy shared by provider generations.
use std::sync::{
    atomic::{AtomicU16, AtomicU8, Ordering},
    Arc,
};

/// When dispatch may request another grant for the installed access token.
#[derive(Debug, Clone, Copy)]
pub enum RefreshPolicy {
    Proactive,
    OnExpiry,
    Rejected,
}

/// A single provider/account/version's latest grant, shared across catalog
/// publications. A different access or refresh token starts a fresh history.
#[derive(Clone, Default)]
pub struct RenewalHistory(Arc<tokio::sync::Mutex<Option<Grant>>>);

struct Grant {
    fingerprint: [u8; 32],
    status: Arc<GrantStatus>,
}

impl std::fmt::Debug for RenewalHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RenewalHistory(<opaque>)")
    }
}

impl RenewalHistory {
    pub async fn for_access(&self, access: &str) -> Arc<GrantStatus> {
        self.observe(fingerprint(access, "")).await
    }

    pub(crate) async fn observe(&self, fingerprint: [u8; 32]) -> Arc<GrantStatus> {
        let mut slot = self.0.lock().await;
        if let Some(grant) = slot
            .as_ref()
            .filter(|grant| grant.fingerprint == fingerprint)
        {
            return grant.status.clone();
        }
        let status = Arc::new(GrantStatus::default());
        *slot = Some(Grant {
            fingerprint,
            status: status.clone(),
        });
        status
    }
}

/// A response head addresses exactly one grant. Late callbacks can neither
/// affect a new grant nor re-arm a replacement that already succeeded.
#[derive(Debug, Default)]
pub struct GrantStatus {
    provider: AtomicU8,
    pub(crate) refused: AtomicU16,
}

impl GrantStatus {
    const INITIAL: u8 = 0;
    const PENDING: u8 = 1;
    const REJECTED: u8 = 2;
    const ACCEPTED: u8 = 3;

    pub fn policy(&self) -> RefreshPolicy {
        match self.provider.load(Ordering::Acquire) {
            Self::PENDING => RefreshPolicy::OnExpiry,
            Self::REJECTED => RefreshPolicy::Rejected,
            _ => RefreshPolicy::Proactive,
        }
    }

    pub fn pending(&self) {
        let _ = self.provider.compare_exchange(
            Self::INITIAL,
            Self::PENDING,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub fn rejected(&self) {
        let _ = self.provider.compare_exchange(
            Self::PENDING,
            Self::REJECTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub fn accepted(&self) {
        self.provider.store(Self::ACCEPTED, Ordering::Release);
    }

    /// Latch an unchanged recovery result as rejected even if this same grant
    /// had previously been accepted before a later 401/403.
    pub fn reject_unchanged(&self) {
        self.provider.store(Self::REJECTED, Ordering::Release);
    }
}

pub(crate) fn fingerprint(access: &str, refresh: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::new()
        .chain_update(access.len().to_le_bytes())
        .chain_update(access.as_bytes())
        .chain_update(refresh.as_bytes())
        .finalize()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_grant_rejected_unchanged_latches() {
        let status = GrantStatus::default();
        status.accepted();
        assert!(matches!(status.policy(), RefreshPolicy::Proactive));
        status.reject_unchanged();
        assert!(matches!(status.policy(), RefreshPolicy::Rejected));
    }
}
