//! Shared support for the effective-authority acceptance witnesses.
//!
//! Laws (commission + review HOLD): input-order equivalence;
//! every contributor class changes the receipt on a semantic change; equivalent
//! resolved graphs hash equally despite provenance input order;
//! delimiter/collision adversaries; precedence conflicts typed and
//! deterministic; plugin vs MCP are distinct classes; config discriminant is not
//! spoofable by a custom label; permission authority SCOPE is part of the
//! decision; secret material absent from Debug/canonical bytes/receipt; the
//! graph is immutable after construction; illegal empty identities are
//! unrepresentable.
//!
//! # Released from `pending/` by L2
//!
//! These witnesses were preserved as `.rs.pending` bodies because
//! `SnapshotBuilder::model` requires a registry-issued `ResolvedModelTarget` and
//! nothing in the workspace could issue one. L2 built the issuing owner, so the
//! release condition is discharged **through the real path**: [`issue`] below
//! calls `ModelRegistry::issue`, the only public route there is.
//!
//! Nothing here widens visibility. `ResolvedModelTarget::resolve` is still
//! crate-private to `grapt-types`, there is no test-support Cargo feature, no
//! `#[cfg(test)] pub(crate)`, no `doc(hidden)` and no `unvouched()`-style mint.
//! A caller still cannot assert a base model or a family: both arrive from a
//! loaded catalog release, exactly as they do in production.
//!
//! # Why the model is coordinates rather than a target
//!
//! `ResolvedModelTarget` is deliberately not `Clone` — one issuance admits one
//! authority graph — and these witnesses clone a [`Parts`] bundle, tweak one
//! class and compare receipts. So `Parts` carries the *coordinates*, and every
//! `snapshot()` issues a fresh target from its own one-row release. That is the
//! same shape the captured helper had, where each `model_ref` call also minted
//! its own catalog, and it is faithful to what the graph actually encodes:
//! `model_node` lowers provider, model and variant, so two issuances of one
//! coordinate hash equally and the receipt witnesses stay meaningful.

use grapt_config::policy::{
    AuthorityRealm, ConfigLayer, ConfigSource, ContributionAuthority, CredentialFingerprint,
    EnvExposure, EnvVarName, KeyVersion, PermissionDecision, PermissionScope,
    PhysicalAttemptAuthoritySnapshot, PolicyError, Secret, ServiceActivation, ServiceKind,
    SnapshotBuilder, ToolName, ToolVisibility,
};
use grapt_types::{
    AuthoritySource, CapabilityId, LayerName, ModelRegistry, ProjectId, ProviderId, RoutingRequest,
    ServiceGeneration, ServiceSlotId, SessionId,
};

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

// ---- helpers (test-only; panic on a malformed literal, never unwrap/expect) -

pub fn provider(s: &str) -> ProviderId {
    ProviderId::new(s).unwrap_or_else(|| panic!("provider id {s:?}"))
}

/// The model coordinates one graph is built over.
///
/// Strings rather than ids because a `Parts` is cloned and re-issued; the ids
/// are minted at issue time from a release that declares them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCoordinates {
    pub provider: String,
    pub model: String,
    pub variant: Option<String>,
}

impl ModelCoordinates {
    fn ids(
        &self,
    ) -> (
        ProviderId,
        grapt_types::ModelId,
        Option<grapt_types::ModelVariantId>,
    ) {
        let model = grapt_types::ModelId::new(&self.model)
            .unwrap_or_else(|| panic!("invalid test model {:?}", self.model));
        let variant = self.variant.as_deref().map(|name| {
            grapt_types::ModelVariantId::new(name)
                .unwrap_or_else(|| panic!("invalid test variant {name:?}"))
        });
        (provider(&self.provider), model, variant)
    }
}

pub fn coordinates(prov: &str, model: &str, variant: Option<&str>) -> ModelCoordinates {
    ModelCoordinates {
        provider: prov.to_owned(),
        model: model.to_owned(),
        variant: variant.map(str::to_owned),
    }
}

/// A registry over a one-row release declaring `coords`.
///
/// Base model and family are catalog truth, so they are declared by the release
/// rather than asserted at the call site — the family is derived from the
/// provider, which is all these witnesses need and which no witness here asks a
/// question about.
pub fn registry(coords: &ModelCoordinates) -> ModelRegistry {
    let (provider, model, variant) = coords.ids();
    let base_model =
        grapt_types::BaseModelId::new(&coords.model).unwrap_or_else(|| panic!("base model id"));
    let family = grapt_types::ModelFamilyId::new(&coords.provider)
        .unwrap_or_else(|| panic!("model family id"));
    let record = grapt_types::ModelCatalogRecord::new(provider, model, base_model, family, variant);
    let catalog = match grapt_types::ModelCatalogVersion::new("test-catalog")
        .and_then(|version| grapt_types::ModelCatalog::load(version, vec![record]))
    {
        Some(catalog) => catalog,
        None => panic!("test catalog"),
    };
    ModelRegistry::install(catalog)
}

pub fn routing_request() -> RoutingRequest {
    RoutingRequest {
        route: grapt_types::ModelRouteId::new("rt_1").unwrap_or_else(|| panic!("route id")),
        account: grapt_types::AccountId::new("acct_1").unwrap_or_else(|| panic!("account id")),
        credential_version: grapt_types::CredentialVersion::new("1")
            .unwrap_or_else(|| panic!("credential version")),
        policy: grapt_types::PolicyVersion::new("pol_1")
            .unwrap_or_else(|| panic!("policy version")),
    }
}

/// Issue a routing target for `coords` through the REAL issuance path.
///
/// This is the line the release condition is about.
pub fn issue(reg: &ModelRegistry, coords: &ModelCoordinates) -> grapt_types::ResolvedModelTarget {
    let (provider, model, variant) = coords.ids();
    reg.issue(&provider, &model, variant.as_ref(), routing_request())
        .unwrap_or_else(|refusal| panic!("registry refused a row it declares: {refusal:?}"))
}

pub fn derived_capability(s: &str) -> Option<CapabilityId> {
    // Capability identity is derived from resolved coordinates, never authored
    // from a string (amendment §8.1). These tests model one capability per
    // action name, so the action becomes the program coordinate.
    if s.is_empty() {
        return None;
    }
    Some(CapabilityId::derive(&grapt_types::ResolvedCapability::new(
        grapt_types::EffectClass::ToolInvoke,
        Some(grapt_types::ProgramIdentity::new(
            grapt_types::PathIdentity::canonical(s),
            Vec::new(),
            grapt_types::PathIdentity::Unresolvable,
            Vec::new(),
        )),
        grapt_types::FilesystemAuthority::default(),
        grapt_types::EgressAuthority::default(),
        grapt_types::RealizedEnforcement::HarnessOnly,
    )))
}

pub fn fallback_authority() -> &'static AuthoritySource {
    // The corrected vocabulary requires a default-policy decision to name its
    // exact policy version; a bare `Fallback` marker no longer exists.
    static FALLBACK: std::sync::OnceLock<AuthoritySource> = std::sync::OnceLock::new();
    FALLBACK.get_or_init(|| AuthoritySource::DefaultPolicy {
        policy: grapt_types::PolicyVersion::new("default")
            .unwrap_or_else(|| unreachable!("non-empty policy version")),
    })
}

pub fn capability(s: &str) -> CapabilityId {
    derived_capability(s).unwrap_or_else(|| panic!("capability id {s:?}"))
}

pub fn slot(s: &str) -> ServiceSlotId {
    ServiceSlotId::new(s).unwrap_or_else(|| panic!("slot id"))
}

pub fn tool_name(s: &str) -> ToolName {
    ToolName::new(s).unwrap_or_else(|| panic!("tool name"))
}

pub fn env_name(s: &str) -> EnvVarName {
    EnvVarName::new(s).unwrap_or_else(|| panic!("env name"))
}

pub fn layer(s: &str) -> AuthoritySource {
    match LayerName::new(s) {
        Some(layer) => AuthoritySource::PolicyLayer { layer },
        None => panic!("layer name"),
    }
}

/// ONE identity authority for the whole inventory, with a fixed realm and key
/// version.
///
/// That is not test convenience — it is the law under test. A per-call or
/// randomly keyed authority would mint a different identity for the same value
/// every time, and every receipt-equality witness here would fail for a reason
/// that has nothing to do with what it is asserting. The stable realm/key-version
/// is what keeps the graph content-addressed.
pub fn authority() -> &'static ContributionAuthority {
    static AUTHORITY: std::sync::OnceLock<ContributionAuthority> = std::sync::OnceLock::new();
    AUTHORITY.get_or_init(|| {
        let realm =
            AuthorityRealm::new("grapt-pending").unwrap_or_else(|| unreachable!("non-empty realm"));
        let version =
            KeyVersion::new("v1").unwrap_or_else(|| unreachable!("non-empty key version"));
        ContributionAuthority::new(realm, version, Secret::new(b"owner-held-key".to_vec()))
    })
}

pub fn config_layer(rank: u64, source: ConfigSource, content: &[u8]) -> ConfigLayer {
    ConfigLayer::new(authority(), rank, source, &Secret::new(content.to_vec()))
}

pub fn env_exposure(name: &str, value: &[u8]) -> EnvExposure {
    EnvExposure::new(authority(), env_name(name), &Secret::new(value.to_vec()))
}

pub fn session(s: &str) -> SessionId {
    s.parse()
        .unwrap_or_else(|e| panic!("session id {s:?}: {e}"))
}

pub fn project(s: &str) -> ProjectId {
    ProjectId::new(s).unwrap_or_else(|| panic!("project id {s:?}"))
}

/// A cloneable bundle of contributors. Tests clone it, tweak one class, and
/// compare receipts.
#[derive(Clone)]
pub struct Parts {
    pub model: ModelCoordinates,
    pub config: Vec<ConfigLayer>,
    pub credentials: Vec<CredentialFingerprint>,
    pub services: Vec<ServiceActivation>,
    pub permissions: Vec<PermissionDecision>,
    pub tools: Vec<ToolVisibility>,
    pub environment: Vec<EnvExposure>,
}

pub fn credential(provider_name: &str, record: &str, version: &str) -> CredentialFingerprint {
    CredentialFingerprint {
        provider: provider(provider_name),
        record: grapt_types::CredentialRecordId::new(record)
            .unwrap_or_else(|| panic!("invalid test credential record {record:?}")),
        version: grapt_types::CredentialVersion::new(version)
            .unwrap_or_else(|| panic!("invalid test credential version {version:?}")),
    }
}

pub fn baseline() -> Parts {
    Parts {
        model: coordinates("anthropic", "claude-fable-5", Some("2026")),
        config: vec![
            config_layer(0, ConfigSource::Default, b"default-config"),
            config_layer(10, ConfigSource::ProjectFile, b"project-config"),
        ],
        credentials: vec![credential("anthropic", "cred-1", "1")],
        services: vec![ServiceActivation {
            kind: ServiceKind::Plugin,
            slot: slot("plugin.git"),
            generation: ServiceGeneration::new(3),
        }],
        permissions: vec![PermissionDecision {
            capability: capability("fs.read"),
            authority: layer("owner-floor"),
            scope: PermissionScope::Always(project("prj_main")),
        }],
        tools: vec![ToolVisibility {
            tool: tool_name("bash"),
            required: capability("shell.exec"),
            visible: true,
        }],
        environment: vec![env_exposure("PATH", b"/usr/bin:/bin")],
    }
}

impl Parts {
    pub fn snapshot(&self) -> Result<PhysicalAttemptAuthoritySnapshot, PolicyError> {
        let registry = registry(&self.model);
        let mut b = SnapshotBuilder::new();
        b.model(issue(&registry, &self.model))?;
        for cred in &self.credentials {
            b.credential(cred.clone())?;
        }
        for service in &self.services {
            b.service(service.clone())?;
        }
        for perm in &self.permissions {
            b.permission(perm.clone())?;
        }
        for tool in &self.tools {
            b.tool(tool.clone())?;
        }
        for env in &self.environment {
            b.environment(env.clone())?;
        }
        b.build(self.config.clone())
    }

    pub fn receipt_id(&self) -> Result<String, Box<dyn std::error::Error>> {
        Ok(self.snapshot()?.receipt()?.id().as_str().to_owned())
    }
}
