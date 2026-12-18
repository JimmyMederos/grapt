//! OAuth uses the same staged publication and recovery as API keys, and its
//! model listing can be replaced alone.
use super::*;
use grapt_login::vault::{ApiDestination, OAuthRefreshDestination};

impl Store {
    /// Publish an account-pinned OAuth snapshot after issuer and model validation.
    /// The material is sealed at its explicit state reference; no raw access-token
    /// projection is created. Preparation and metadata commit share the writer.
    #[allow(clippy::too_many_arguments)]
    pub fn install_oauth_with<T>(
        &mut self,
        records: &Connections,
        connection: &ProviderId,
        secret: VaultSecret,
        binding: &DestinationBinding,
        issuer: &str,
        listing: &[u8],
        updated: Timestamp,
        prepare: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<(T, InstallCommit)> {
        self.require_no_install()?;
        let account = match secret.expose() {
            CredentialView::OAuth { account, .. } => account,
            CredentialView::AzureCli
            | CredentialView::VertexAdc
            | CredentialView::AwsChain(_)
            | CredentialView::ApiKey(_)
            | CredentialView::VertexServiceAccount { .. }
            | CredentialView::WatsonxIam { .. } => {
                return Err(invalid("OAuth install requires OAuth material"))
            }
        };
        let expected = DestinationBinding::oauth(
            ApiDestination::parse(binding.api_origin()).map_err(vault_error)?,
            OAuthRefreshDestination::parse(issuer).map_err(vault_error)?,
        );
        if *binding != expected {
            return Err(invalid(
                "OAuth install does not match its API and issuer binding",
            ));
        }
        let _encoded = model::encode(records)?;
        if listing.is_empty() || listing.len() > LISTING_CAP {
            return Err(invalid("connection model listing exceeds its bound"));
        }
        let selected = records
            .connections
            .iter()
            .find(|record| &record.id == connection)
            .ok_or_else(|| invalid("installed connection is absent"))?;
        let intent = Intent {
            oauth: true,
            ..Intent::checked(connection, &selected.credential_file)?
        };
        if selected.method != AuthMethod::OauthDevice
            || selected.family != Family::ChatgptCodex
            || selected.account.as_str() != account
            || selected.credential_format
                != (CredentialFormat::VaultedOAuth {
                    binding: binding.clone(),
                })
            || selected.oauth_file.as_deref() != Some(intent.material().as_str())
            || selected.discovery_file != intent.listing()
        {
            return Err(invalid(
                "installed OAuth material does not match its connection",
            ));
        }
        // When this sign-in began is recorded by `record_sign_in` once it is
        // published and live, never taken from the listing.
        let listing = stripped(listing)?;
        self.install_material(
            records,
            connection,
            Some(secret),
            binding,
            &listing,
            updated,
            intent,
            prepare,
        )
    }

    /// Replace a published OAuth connection's model listing in place. Metadata,
    /// credentials and sign-in state are left alone, and a failure before the
    /// rename keeps the old listing. The listing slot, account and credential
    /// version must still be the ones the caller fetched under: every reconnect
    /// mints a new version, so a reconnect is never overwritten, even one that
    /// returned to the same slot.
    ///
    /// Models the previous listing offered and this one does not are added
    /// to this sign-in's own record ([`SIGN_INS`](crate::store::SIGN_INS)),
    /// only when one exists for its current account and credential version.
    /// The record is written first: a failure after it keeps the old listing,
    /// whose models a reader never counts as retired.
    pub fn refresh_oauth_listing(
        &mut self,
        fetched: &Connection,
        listing: &[u8],
    ) -> io::Result<()> {
        let (connection, discovery_file) = (&fetched.id, fetched.discovery_file.as_str());
        self.require_no_install()?;
        if listing.is_empty() || listing.len() > LISTING_CAP {
            return Err(invalid("connection model listing exceeds its bound"));
        }
        let records = self
            .load()?
            .ok_or_else(|| invalid("connection metadata is absent"))?;
        let selected = records
            .connections
            .iter()
            .find(|record| &record.id == connection)
            .ok_or_else(|| invalid("refreshed connection is absent"))?;
        let intent = Intent::checked(connection, &selected.credential_file)?;
        if selected.method != AuthMethod::OauthDevice
            || selected.family != Family::ChatgptCodex
            || selected.discovery_file != discovery_file
            || selected.account != fetched.account
            || selected.credential_version != fetched.credential_version
            || intent.listing() != discovery_file
        {
            return Err(invalid("refreshed listing does not match its connection"));
        }
        let previous =
            profile_security::read_owner_only_file(&self.root.join(discovery_file), LISTING_CAP)
                .ok();
        let listing = stripped(listing)?;
        let selected = selected.clone();
        self.retire_models(&selected, previous.as_deref(), &listing)?;
        discard(&self.root, &format!(".{discovery_file}.new"), LISTING_CAP)?;
        profile_security::replace_private_file(&self.root, discovery_file, &listing)?;
        sync_directory(&self.root)
    }
}

/// `listing` without the fields no stored listing keeps, whatever the fetched
/// document carries under those names. A listing that is not a JSON object is
/// kept as it is: no reader takes those fields from any listing.
fn stripped(listing: &[u8]) -> io::Result<Vec<u8>> {
    let Ok(serde_json::Value::Object(mut next)) = serde_json::from_slice(listing) else {
        return Ok(listing.to_vec());
    };
    if !crate::store::LOCAL_LISTING_FIELDS
        .iter()
        .any(|field| next.contains_key(*field))
    {
        return Ok(listing.to_vec());
    }
    for field in crate::store::LOCAL_LISTING_FIELDS {
        next.remove(field);
    }
    serde_json::to_vec(&next)
        .ok()
        .filter(|bytes| !bytes.is_empty() && bytes.len() <= LISTING_CAP)
        .ok_or_else(|| invalid("connection model listing exceeds its bound"))
}
