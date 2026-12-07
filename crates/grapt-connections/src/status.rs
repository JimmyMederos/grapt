//! Secret-free status observed under the profile's connection writer.
use crate::store::{AuthMethod, Connection, CredentialFormat, Store};
use grapt_login::{
    profile_security,
    vault::{BackendKind, CredentialVault, CredentialView, SealedFileVault, VaultKey},
};
use grapt_types::Timestamp;
use serde::Serialize;
use std::path::Path;
use zeroize::Zeroizing;

/// Why a connection's status could not be observed. Every variant carries
/// the exact diagnostic its stage produced, so the user-facing text is
/// preserved verbatim and the stage never has to be guessed from the message.
///
/// - [`StatusError::Io`] — the store or a credential/sign-in file could not
///   be opened or read.
/// - [`StatusError::Auth`] — the credential vault or the sign-in state
///   refused observation.
/// - [`StatusError::Refused`] — what was read violated its shape: absent
///   metadata, an absent state reference, or a malformed legacy key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusError {
    Io(String),
    Auth(String),
    Refused(String),
}

impl StatusError {
    /// The exact user-facing diagnostic, preserved from the original string.
    pub fn message(&self) -> &str {
        match self {
            Self::Io(message) | Self::Auth(message) | Self::Refused(message) => message,
        }
    }
}

impl std::fmt::Display for StatusError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for StatusError {}

#[derive(Debug, Serialize)]
pub struct ConnectionStatus {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub backend: &'static str,
    pub last4: Option<String>,
    pub status: &'static str,
}

/// The caller supplies time and environment from the service that dispatches.
/// Opening the store also recovers interrupted publication before observation.
pub fn read(
    root: &Path,
    now: Timestamp,
    environment: impl Fn(&str) -> Option<String>,
) -> Result<Vec<ConnectionStatus>, StatusError> {
    let store = Store::open(root).map_err(|error| StatusError::Io(error.to_string()))?;
    let records = store
        .load()
        .map_err(|error| StatusError::Io(error.to_string()))?
        .ok_or_else(|| StatusError::Refused("connection metadata is absent".into()))?;
    let mut result = Vec::with_capacity(records.connections.len());
    for record in records.connections {
        let (backend, last4, status) = if let AuthMethod::Env { name } = &record.method {
            let present = environment(name).is_some_and(|value| {
                grapt_login::vault::VaultSecret::api_key(value.into()).is_ok()
            });
            (
                "environment",
                None,
                if present { "ok" } else { "env-missing" },
            )
        } else {
            describe(root, &record, now)?
        };
        result.push(ConnectionStatus {
            id: record.id.as_str().into(),
            label: record.label,
            provider: record.catalog_provider.as_str().into(),
            backend,
            last4,
            status,
        });
    }
    Ok(result)
}

/// How a credential file is protected, read from its own bytes.
fn stored_kind(stored: &[u8]) -> &'static str {
    backend(if profile_security::is_keystore_sealed(stored) {
        BackendKind::SystemKeystoreEncryption
    } else if profile_security::is_protected(stored) {
        BackendKind::WindowsCurrentUserEncryption
    } else {
        BackendKind::OwnerOnlyLegacyPlaintext
    })
}

fn backend(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::SystemKeystoreEncryption => "system-keystore-encryption",
        BackendKind::WindowsCurrentUserEncryption => "windows-current-user-encryption",
        BackendKind::OwnerOnlyLegacyPlaintext => "owner-only-legacy-plaintext",
    }
}
fn expiry(expires: Timestamp, now: Timestamp) -> &'static str {
    let remaining = expires.as_millis().saturating_sub(now.as_millis());
    if remaining <= 0 {
        "expired"
    } else if remaining <= 48 * 60 * 60 * 1000 {
        "renewal-due"
    } else {
        "ok"
    }
}
fn describe(
    root: &Path,
    record: &Connection,
    now: Timestamp,
) -> Result<(&'static str, Option<String>, &'static str), StatusError> {
    if let Some(binding) = record.credential_format.binding() {
        let file = match &record.credential_format {
            CredentialFormat::VaultedOAuth { .. } => record
                .oauth_file
                .as_deref()
                .ok_or_else(|| StatusError::Refused("OAuth state reference is absent".into()))?,
            _ => &record.credential_file,
        };
        let key = VaultKey::new(record.id.clone(), file)
            .map_err(|error| StatusError::Auth(error.to_string()))?;
        let vault =
            SealedFileVault::open(root).map_err(|error| StatusError::Io(error.to_string()))?;
        let description = vault
            .describe(&key, binding)
            .map_err(|error| StatusError::Auth(error.to_string()))?
            .ok_or_else(|| StatusError::Auth("connected credential is absent".into()))?;
        let status = if matches!(
            record.credential_format,
            CredentialFormat::VaultedOAuth { .. }
        ) {
            let secret = vault
                .get(&key, binding)
                .map_err(|error| StatusError::Auth(error.to_string()))?
                .ok_or_else(|| StatusError::Auth("connected credential is absent".into()))?;
            match secret.expose() {
                CredentialView::OAuth { expires_at, .. } => expiry(expires_at, now),
                CredentialView::AzureCli
                | CredentialView::VertexAdc
                | CredentialView::AwsChain(_)
                | CredentialView::ApiKey(_)
                | CredentialView::VertexServiceAccount { .. }
                | CredentialView::WatsonxIam { .. } => {
                    return Err(StatusError::Auth(
                        "OAuth credential contains an API key".into(),
                    ))
                }
            }
        } else {
            "ok"
        };
        return Ok((backend(description.backend), description.last4, status));
    }
    if let Some(state) = &record.oauth_file {
        let files = grapt_login::chatgpt::SignInFiles::new(state, &record.credential_file)
            .map_err(|error| StatusError::Auth(error.to_string()))?;
        let tokens = files
            .load(root)
            .map_err(|error| StatusError::Io(error.to_string()))?
            .ok_or_else(|| StatusError::Auth("connected OAuth state is absent".into()))?;
        let stored = Zeroizing::new(
            profile_security::read_owner_only_file(
                &root.join(state),
                profile_security::stored_bound(32 * 1024),
            )
            .map_err(|error| StatusError::Io(error.to_string()))?,
        );
        let kind = stored_kind(&stored);
        return Ok((kind, None, expiry(tokens.expires_at, now)));
    }
    let stored = Zeroizing::new(
        profile_security::read_owner_only_file(
            &root.join(&record.credential_file),
            profile_security::stored_bound(4096),
        )
        .map_err(|error| StatusError::Io(error.to_string()))?,
    );
    let kind = stored_kind(&stored);
    let plaintext = Zeroizing::new(
        profile_security::open(&stored, 4096)
            .map_err(|error| StatusError::Auth(error.to_string()))?,
    );
    let value = std::str::from_utf8(&plaintext)
        .map_err(|_| StatusError::Refused("legacy API key is malformed".into()))?
        .trim_end_matches(['\r', '\n']);
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(StatusError::Refused("legacy API key is malformed".into()));
    }
    let last4 = if value.chars().count() > 4 {
        let mut last: Vec<_> = value.chars().rev().take(4).collect();
        last.reverse();
        Some(last.into_iter().collect())
    } else {
        None
    };
    Ok((kind, last4, "ok"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expiry_distinguishes_expired_renewal_due_and_usable_without_renewing() {
        let now = Timestamp::from_millis(100);
        assert_eq!(expiry(Timestamp::from_millis(100), now), "expired");
        assert_eq!(expiry(Timestamp::from_millis(101), now), "renewal-due");
        assert_eq!(
            expiry(Timestamp::from_millis(100 + 48 * 60 * 60 * 1000), now),
            "renewal-due"
        );
        assert_eq!(
            expiry(Timestamp::from_millis(101 + 48 * 60 * 60 * 1000), now),
            "ok"
        );
    }
}
