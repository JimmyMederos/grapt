//! A profile's provider connections.
//!
//! The approved connections design (dated 2026-11-02, kept on the box under
//! /srv/grapt/diagnostics) moves a profile from one provider block to many connections. This first slice (C0)
//! replaces an existing profile's ChatGPT sign-in in place on today's
//! single-provider layout; the connection store generalizes it.

pub mod catalog;
pub mod chatgpt;
pub mod setup;
pub mod store;

pub mod status {
    //! Secret-free status observed under the profile's connection writer.
    use crate::store::{AuthMethod, Connection, CredentialFormat, Store};
    use grapt_login::{
        chatgpt::SignInError,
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
    /// A causal variant also keeps the typed failure that produced it, reachable
    /// through [`std::error::Error::source`].
    ///
    /// - [`StatusError::Io`] — the store or a credential/sign-in file could not
    ///   be opened or read; the failure is kept as the cause.
    /// - [`StatusError::Auth`] — the credential vault or the sign-in state
    ///   refused observation; a typed refusal is kept as the cause, and an
    ///   absence carries none.
    /// - [`StatusError::Parse`] — metadata that was read promised a JSON shape
    ///   and did not keep it: a damaged connections document or sign-in state;
    ///   the failure is kept as the cause.
    /// - [`StatusError::Refused`] — what was read violated its shape: absent
    ///   metadata, an absent state reference, or a malformed legacy key.
    #[derive(Debug)]
    pub enum StatusError {
        Io(String, Cause),
        Auth(String, Option<Cause>),
        Parse(String, Cause),
        Refused(String),
    }

    /// The typed failure behind a causal variant, kept for [`std::error::Error::source`].
    type Cause = Box<dyn std::error::Error + Send + Sync>;

    impl StatusError {
        /// The exact user-facing diagnostic, preserved from the original string.
        pub fn message(&self) -> &str {
            match self {
                Self::Io(message, _)
                | Self::Auth(message, _)
                | Self::Parse(message, _)
                | Self::Refused(message) => message,
            }
        }
    }

    impl std::fmt::Display for StatusError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.message())
        }
    }

    /// Equality is the diagnostic contract: the stage and its exact message. The
    /// kept causes are opaque typed failures, not part of the message identity.
    impl PartialEq for StatusError {
        fn eq(&self, other: &Self) -> bool {
            self.message() == other.message()
                && std::mem::discriminant(self) == std::mem::discriminant(other)
        }
    }

    impl Eq for StatusError {}

    impl std::error::Error for StatusError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match self {
                Self::Refused(_) => None,
                Self::Io(_, cause) | Self::Parse(_, cause) => Some(cause.as_ref()),
                Self::Auth(_, Some(cause)) => Some(cause.as_ref()),
                Self::Auth(_, None) => None,
            }
        }
    }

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
        let store = Store::open(root)
            .map_err(|error| StatusError::Io(error.to_string(), Box::new(error)))?;
        let records = store
            .load()
            .map_err(|error| {
                let message = error.to_string();
                // The store marks a shape or bound violation as InvalidData;
                // every other kind is a failure to read the document at all.
                if error.kind() == std::io::ErrorKind::InvalidData {
                    StatusError::Parse(message, Box::new(error))
                } else {
                    StatusError::Io(message, Box::new(error))
                }
            })?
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
                CredentialFormat::VaultedOAuth { .. } => {
                    record.oauth_file.as_deref().ok_or_else(|| {
                        StatusError::Refused("OAuth state reference is absent".into())
                    })?
                }
                _ => &record.credential_file,
            };
            let key = VaultKey::new(record.id.clone(), file)
                .map_err(|error| StatusError::Auth(error.to_string(), Some(Box::new(error))))?;
            let vault = SealedFileVault::open(root)
                .map_err(|error| StatusError::Io(error.to_string(), Box::new(error)))?;
            let description = vault
                .describe(&key, binding)
                .map_err(|error| StatusError::Auth(error.to_string(), Some(Box::new(error))))?
                .ok_or_else(|| StatusError::Auth("connected credential is absent".into(), None))?;
            let status = if matches!(
                record.credential_format,
                CredentialFormat::VaultedOAuth { .. }
            ) {
                let secret = vault
                    .get(&key, binding)
                    .map_err(|error| StatusError::Auth(error.to_string(), Some(Box::new(error))))?
                    .ok_or_else(|| {
                        StatusError::Auth("connected credential is absent".into(), None)
                    })?;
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
                            None,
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
                .map_err(|error| StatusError::Auth(error.to_string(), Some(Box::new(error))))?;
            let tokens = files
                .load(root)
                .map_err(sign_in_failure)?
                .ok_or_else(|| StatusError::Auth("connected OAuth state is absent".into(), None))?;
            let stored = Zeroizing::new(
                profile_security::read_owner_only_file(
                    &root.join(state),
                    profile_security::stored_bound(32 * 1024),
                )
                .map_err(|error| StatusError::Io(error.to_string(), Box::new(error)))?,
            );
            let kind = stored_kind(&stored);
            return Ok((kind, None, expiry(tokens.expires_at, now)));
        }
        let stored = Zeroizing::new(
            profile_security::read_owner_only_file(
                &root.join(&record.credential_file),
                profile_security::stored_bound(4096),
            )
            .map_err(|error| StatusError::Io(error.to_string(), Box::new(error)))?,
        );
        let kind = stored_kind(&stored);
        let plaintext = Zeroizing::new(
            profile_security::open(&stored, 4096)
                .map_err(|error| StatusError::Auth(error.to_string(), Some(Box::new(error))))?,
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

    /// How a sign-in state failure maps onto observation: stored state that was
    /// read but is damaged is a parse failure; every other refusal is an I/O
    /// failure. Every variant is named so a new one forces this decision.
    fn sign_in_failure(error: SignInError) -> StatusError {
        let damaged = match &error {
            SignInError::Damaged(..) => true,
            SignInError::Request(_)
            | SignInError::Refused { .. }
            | SignInError::Malformed(_)
            | SignInError::TimedOut
            | SignInError::AccountChanged
            | SignInError::ProfileChanged
            | SignInError::Expired(_)
            | SignInError::Unfinished
            | SignInError::Store(_)
            | SignInError::Unreadable { .. } => false,
        };
        let message = error.to_string();
        if damaged {
            StatusError::Parse(message, Box::new(error))
        } else {
            StatusError::Io(message, Box::new(error))
        }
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
}
