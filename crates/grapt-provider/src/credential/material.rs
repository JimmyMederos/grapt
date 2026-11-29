//! Private credential material and its request-scoped lease.
use std::sync::Arc;

use super::{
    contract::{CredentialError, CredentialPlacement, CredentialUseAuthority},
    destination, messages,
    messages::MessagesAuthMode,
    request_auth::RequestAuthenticator,
};
use grapt_types::{AccountId, CredentialVersion, Secret};

enum Material {
    Header(Secret<String>),
    RequestAuthentication(Arc<dyn RequestAuthenticator>),
}

/// One injected credential, held by an opener for its lifetime and leased per
/// attempt. Derives nothing — see the module note.
#[allow(
    missing_debug_implementations,
    reason = "it owns secret material; a formatter over it is a read channel"
)]
pub struct ProviderCredential {
    account: AccountId,
    credential_version: CredentialVersion,
    placement: CredentialPlacement,
    material: Material,
    destination: Option<String>,
    messages: Option<messages::MessagesBinding>,
    use_authority: Option<Arc<dyn CredentialUseAuthority>>,
    cloudflare: Option<grapt_types::cloudflare::CloudflareGatewayScope>,
}

impl ProviderCredential {
    /// Inject a credential the caller already holds.
    ///
    /// This crate reads no store, so a credential exists
    /// here only because its owner passed it in, and the owner remains the
    /// only thing that can refresh or revoke it.
    pub fn inject(
        account: AccountId,
        credential_version: CredentialVersion,
        placement: CredentialPlacement,
        secret: Secret<String>,
    ) -> Result<Self, CredentialError> {
        validate(secret.expose())?;
        if matches!(
            placement,
            CredentialPlacement::AwsSigV4
                | CredentialPlacement::AzureEntra
                | CredentialPlacement::VertexAdc
        ) {
            return Err(CredentialError::InvalidRequest);
        }
        Ok(Self {
            account,
            credential_version,
            placement,
            material: Material::Header(secret),
            destination: None,
            messages: None,
            use_authority: None,
            cloudflare: None,
        })
    }

    /// Inject the selected Azure resource authorization owner.
    pub fn inject_azure(
        account: AccountId,
        credential_version: CredentialVersion,
        signer: Arc<dyn RequestAuthenticator>,
        destination: &str,
    ) -> Result<Self, CredentialError> {
        Self {
            account,
            credential_version,
            placement: CredentialPlacement::AzureEntra,
            material: Material::RequestAuthentication(signer),
            destination: None,
            messages: None,
            use_authority: None,
            cloudflare: None,
        }
        .bind_destination(destination)
    }

    /// Inject a destination-bound AWS signer held by the credential owner.
    pub fn inject_vertex_adc(
        account: AccountId,
        credential_version: CredentialVersion,
        signer: Arc<dyn RequestAuthenticator>,
        destination: &str,
    ) -> Result<Self, CredentialError> {
        Self {
            account,
            credential_version,
            placement: CredentialPlacement::VertexAdc,
            material: Material::RequestAuthentication(signer),
            destination: None,
            messages: None,
            use_authority: None,
            cloudflare: None,
        }
        .bind_destination(destination)
    }

    pub fn inject_aws(
        account: AccountId,
        credential_version: CredentialVersion,
        signer: Arc<dyn RequestAuthenticator>,
        destination: &str,
    ) -> Result<Self, CredentialError> {
        Self {
            account,
            credential_version,
            placement: CredentialPlacement::AwsSigV4,
            material: Material::RequestAuthentication(signer),
            destination: None,
            messages: None,
            use_authority: None,
            cloudflare: None,
        }
        .bind_destination(destination)
    }

    /// Attach the source owner's future-use check. Already-issued leases settle
    /// independently; every new lease must still belong to its connection.
    pub fn with_use_authority(mut self, authority: Arc<dyn CredentialUseAuthority>) -> Self {
        self.use_authority = Some(authority);
        self
    }

    /// Retain the storage owner's approved API origin. Once bound, an existing
    /// capability cannot be repurposed by editing the configured endpoint.
    pub fn bind_destination(mut self, url: &str) -> Result<Self, CredentialError> {
        let origin = destination::origin(url)?;
        if self
            .destination
            .as_ref()
            .is_some_and(|bound| bound != &origin)
        {
            return Err(CredentialError::DestinationMismatch);
        }
        self.destination = Some(origin);
        Ok(self)
    }

    pub(crate) fn keeps_destination(&self, lease: &CredentialLease) -> bool {
        self.destination == lease.destination
            && self.messages == lease.messages
            && self.cloudflare == lease.cloudflare
    }

    /// Capture the approved base together with the native Messages auth mode.
    pub fn bind_messages_destination(
        mut self,
        base: &str,
        mode: MessagesAuthMode,
    ) -> Result<Self, CredentialError> {
        if self.placement != mode.placement() {
            return Err(CredentialError::DestinationMismatch);
        }
        let binding = messages::MessagesBinding::new(base, mode)?;
        if self.messages.as_ref().is_some_and(|held| held != &binding) {
            return Err(CredentialError::DestinationMismatch);
        }
        self = self.bind_destination(base)?;
        self.messages = Some(binding);
        Ok(self)
    }
    pub(crate) fn messages_auth(&self) -> MessagesAuthMode {
        self.messages
            .as_ref()
            .map_or(MessagesAuthMode::ApiKey, |held| held.mode)
    }
    pub(crate) fn check_messages_base(&self, base: &str) -> Result<(), CredentialError> {
        match &self.messages {
            Some(binding) => binding.check_base(base),
            None => Ok(()),
        }
    }
    pub fn bind_cloudflare(
        mut self,
        scope: grapt_types::cloudflare::CloudflareGatewayScope,
    ) -> Result<Self, CredentialError> {
        if self
            .cloudflare
            .as_ref()
            .is_some_and(|bound| bound != &scope)
        {
            return Err(CredentialError::DestinationMismatch);
        }
        self.cloudflare = Some(scope);
        Ok(self)
    }
    pub(crate) fn cloudflare(&self) -> Option<&grapt_types::cloudflare::CloudflareGatewayScope> {
        self.cloudflare.as_ref()
    }

    pub fn account(&self) -> &AccountId {
        &self.account
    }

    pub fn credential_version(&self) -> &CredentialVersion {
        &self.credential_version
    }

    pub fn placement(&self) -> CredentialPlacement {
        self.placement
    }

    /// Mint one per-attempt lease from the held material.
    ///
    /// Crate-private. The re-wrap through [`Secret::expose`] is deliberate and
    /// auditable: `Secret<T>` is not `Clone`, so this is the one place in the
    /// crate where the material is copied, and it is copied into a value whose
    /// lifetime is one PhysicalAttempt.
    pub(crate) fn lease(&self) -> Result<CredentialLease, CredentialError> {
        if let Some(authority) = &self.use_authority {
            authority.validate()?;
        }
        let mut lease = match &self.material {
            Material::Header(secret) => CredentialLease::issue(
                self.account.clone(),
                self.credential_version.clone(),
                self.placement,
                Secret::new(secret.expose().clone()),
            )?,
            Material::RequestAuthentication(signer) => CredentialLease {
                account: self.account.clone(),
                credential_version: self.credential_version.clone(),
                placement: self.placement,
                material: Material::RequestAuthentication(signer.clone()),
                destination: None,
                messages: None,
                cloudflare: None,
            },
        };
        lease.destination = self.destination.clone();
        lease.messages = self.messages.clone();
        lease.cloudflare = self.cloudflare.clone();
        Ok(lease)
    }
}

/// One attempt's credential, held for exactly one PhysicalAttempt.
///
/// Derives nothing, for the reasons in the module note.
#[allow(
    missing_debug_implementations,
    reason = "a formatter over a credential lease is a read channel; see the module note"
)]
pub struct CredentialLease {
    account: AccountId,
    credential_version: CredentialVersion,
    placement: CredentialPlacement,
    material: Material,
    destination: Option<String>,
    messages: Option<messages::MessagesBinding>,
    cloudflare: Option<grapt_types::cloudflare::CloudflareGatewayScope>,
}

impl CredentialLease {
    pub(crate) fn messages_auth(&self) -> MessagesAuthMode {
        self.messages
            .as_ref()
            .map_or(MessagesAuthMode::ApiKey, |held| held.mode)
    }

    pub(crate) fn cloudflare(&self) -> Option<&grapt_types::cloudflare::CloudflareGatewayScope> {
        self.cloudflare.as_ref()
    }
    /// Crate-private issuance. The credential owner mints this through
    /// [`ProviderCredential::lease`]; an adapter consumes it. There is no
    /// public path from loose parts to a lease, which is what stops an adapter
    /// being handed material that was never injected through the capability.
    pub(crate) fn issue(
        account: AccountId,
        credential_version: CredentialVersion,
        placement: CredentialPlacement,
        secret: Secret<String>,
    ) -> Result<Self, CredentialError> {
        validate(secret.expose())?;
        if matches!(
            placement,
            CredentialPlacement::AwsSigV4
                | CredentialPlacement::AzureEntra
                | CredentialPlacement::VertexAdc
        ) {
            return Err(CredentialError::InvalidRequest);
        }
        Ok(Self {
            account,
            credential_version,
            placement,
            material: Material::Header(secret),
            destination: None,
            messages: None,
            cloudflare: None,
        })
    }

    pub fn account(&self) -> &AccountId {
        &self.account
    }

    pub fn credential_version(&self) -> &CredentialVersion {
        &self.credential_version
    }

    pub fn placement(&self) -> CredentialPlacement {
        self.placement
    }

    /// Redact a bounded local diagnostic without exposing credential material.
    pub(crate) fn error_preview(&self, bytes: &[u8]) -> crate::MaskedErrorText {
        match &self.material {
            Material::Header(secret) => crate::error_mask::mask(bytes, secret.expose()),
            // A chain has several rotating secrets, none available to this
            // crate, so shape-based masking cannot vouch for the body: withhold it.
            Material::RequestAuthentication(_) => {
                crate::error_mask::mask(b"Credential error body withheld", "")
            }
        }
    }

    /// Resolve owner-held authentication after the complete request is staged.
    pub(crate) async fn authenticate(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, CredentialError> {
        let Material::RequestAuthentication(signer) = &self.material else {
            return Ok(request);
        };
        let request = self.place(request)?;
        let (client, request) = request.build_split();
        let request = signer
            .authenticate(request.map_err(|_| CredentialError::InvalidRequest)?)
            .await?;
        Ok(reqwest::RequestBuilder::from_parts(client, request))
    }

    /// Place this credential on a request.
    ///
    /// Crate-private and **consuming-by-borrow with no return of material**:
    /// the secret is read here, written into one header, and nothing that
    /// contains it comes back. There is no `expose`, no `as_str`, and no
    /// `authorization()` accessor returning a `String` a caller could log — the
    /// previous Codex-local design had exactly such a private accessor, and
    /// raw credential material still has only a header as a destination.
    /// `error_preview` compares it privately and returns masked diagnostic text,
    /// never the material or a credential accessor.
    pub(crate) fn place(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, CredentialError> {
        // Inspect the actual request, including renewal's already-built body,
        // before reading the secret. Production clients refuse all redirects.
        let (client, request) = request.build_split();
        let request = request.map_err(|_| CredentialError::InvalidRequest)?;
        if let Some(expected) = &self.destination {
            if &destination::origin(request.url().as_str())? != expected {
                return Err(CredentialError::DestinationMismatch);
            }
        }
        if let Some(binding) = &self.messages {
            binding.check_url(request.url())?;
        }
        if let Some(scope) = &self.cloudflare {
            destination::cloudflare(scope, request.url())?;
        }
        let request = reqwest::RequestBuilder::from_parts(client, request);
        let Material::Header(secret) = &self.material else {
            return Ok(request);
        };
        let (name, text) = match self.placement {
            CredentialPlacement::AwsSigV4
            | CredentialPlacement::AzureEntra
            | CredentialPlacement::VertexAdc => return Err(CredentialError::InvalidRequest),
            CredentialPlacement::BearerAuthorization => {
                ("authorization", format!("Bearer {}", secret.expose()))
            }
            CredentialPlacement::AnthropicApiKey => ("x-api-key", secret.expose().to_owned()),
            CredentialPlacement::CloudflareGateway => (
                "cf-aig-authorization",
                format!("Bearer {}", secret.expose()),
            ),
            CredentialPlacement::GoogleApiKey => ("x-goog-api-key", secret.expose().to_owned()),
        };
        Ok(match reqwest::header::HeaderValue::from_str(&text) {
            Ok(mut value) => {
                value.set_sensitive(true);
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(reqwest::header::HeaderName::from_static(name), value);
                // Replace the staged header: appending would send both the
                // startup credential and its renewed replacement.
                request.headers(headers)
            }
            // Injection already validates this. Retain the request builder's
            // normal refusal if that invariant is ever violated.
            Err(_) => request.header(name, text),
        })
    }
}

/// The shared injection check.
///
/// Header-safety is checked against the HTTP field-value rule rather than
/// against any vendor's key format: this crate must not encode what an OpenAI
/// or Anthropic key looks like, because a provider that changes its key format
/// would then be refused by a guess this crate had no business making. What it
/// legitimately knows is that a header value cannot contain a control byte.
fn validate(secret: &str) -> Result<(), CredentialError> {
    if secret.is_empty() {
        return Err(CredentialError::SecretEmpty);
    }
    // Visible ASCII plus space and horizontal tab, per the HTTP field-value
    // rule. A byte outside it can never be placed, so it is refused now.
    if secret
        .bytes()
        .any(|byte| (byte < 0x20 && byte != b'\t') || byte == 0x7f)
    {
        return Err(CredentialError::SecretNotHeaderSafe);
    }
    Ok(())
}

impl crate::authority::AccountBoundLease for CredentialLease {
    fn account(&self) -> &AccountId {
        self.account()
    }

    fn credential_version(&self) -> &CredentialVersion {
        self.credential_version()
    }
}
