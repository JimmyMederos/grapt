//! Application fixtures use the ordinary provider transport and execution owner.
use super::*;
use crate::providers::limits::ProductionProviderLimits;
use std::time::Duration;
#[path = "../../tests/support/provider_profile.rs"]
mod provider_profile;
#[path = "../../tests/support/scripted_provider.rs"]
mod scripted_provider;
/// Keeps the scripted provider transport serving for the application's life.
pub(crate) struct Server {
    _transport: scripted_provider::Server,
}

impl Server {
    fn start() -> Result<(Self, std::net::SocketAddr), String> {
        let transport = scripted_provider::Server::start(Vec::new(), |_| false)?;
        let address = transport.address;
        Ok((
            Self {
                _transport: transport,
            },
            address,
        ))
    }
}

pub(crate) fn open(
    root: &Path,
    store: grapt_store::EventStore,
    target: &ResolvedModelTarget,
    hub: Arc<DogfoodEventHub>,
    plugins: Arc<crate::plugin_runtime::PluginRuntime>,
) -> Result<(Arc<ServerApplication>, crate::prompt_driver::PromptDriver), ServerRefusal> {
    open_in_mode(
        root,
        store,
        target,
        hub,
        plugins,
        crate::assembly::Mode::Persistent {
            external_host: false,
        },
    )
}

pub(crate) fn open_in_mode(
    root: &Path,
    store: grapt_store::EventStore,
    target: &ResolvedModelTarget,
    hub: Arc<DogfoodEventHub>,
    plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    mode: crate::assembly::Mode,
) -> Result<(Arc<ServerApplication>, crate::prompt_driver::PromptDriver), ServerRefusal> {
    let failure = |error: String| ServerRefusal::Compose(error);
    let plugins = if plugins.service_root().as_os_str().is_empty() {
        crate::plugin_runtime::PluginRuntime::compose(root)
    } else {
        plugins
    };
    let binding = plugins.clone();
    let (server, address) = Server::start().map_err(failure)?;
    let ids = grapt_store::OsRandomIds::seed().map_err(|error| failure(error.to_string()))?;
    let inputs = root.join(format!("fixture-provider-{}", ids.mint().as_str()));
    std::fs::create_dir_all(root).map_err(|error| failure(error.to_string()))?;
    std::fs::create_dir(&inputs).map_err(|error| failure(error.to_string()))?;
    ensure_service_configuration(root).map_err(|error| failure(error.to_string()))?;
    let config = json!({"store":{"authority":"open-ready"},"product":{"build":"fixture"},
        "provider":{"id":target.provider().as_str(),"model":target.model().as_str(),
            "base_model":target.model().as_str(),"family":"openai-responses", "protocol_family":"openai-responses",
            "route":target.route().as_str(),"account":target.account().as_str(),
            "credential_version":target.credential_version().as_str(),"policy_version":"fixture-policy","variants":[]}});
    let catalog = json!({target.provider().as_str():{"id":target.provider().as_str(),"name":"Fixture provider", "npm":"@ai-sdk/openai", "models":{
        target.model().as_str():{"id":target.model().as_str(),"name":"Fixture model","family":"openai-responses", "tool_call":true,
            "modalities":{"input":["text"],"output":["text"]},"limit":{"context":128000,"output":32000}}}}});
    let listing = json!({"data":[{"id":target.model().as_str(),"max_model_len":128000}]});
    for (name, bytes) in [
        ("grapt.jsonc", serde_json::to_vec(&config)),
        ("model-catalog.json", serde_json::to_vec(&catalog)),
        ("account-models.json", serde_json::to_vec(&listing)),
    ] {
        std::fs::write(
            inputs.join(name),
            bytes.map_err(|error| failure(error.to_string()))?,
        )
        .map_err(|error| failure(error.to_string()))?;
    }
    std::fs::write(
        inputs.join("provider.credential"),
        "synthetic-loopback-provider-secret",
    )
    .map_err(|error| failure(error.to_string()))?;
    provider_profile::configure(&inputs, address).map_err(|error| failure(error.to_string()))?;
    let parts = provider_inputs(&inputs).map_err(failure)?;
    let capacity = std::num::NonZeroUsize::new(8).ok_or_else(|| failure("capacity".into()))?;
    let (app, driver) = crate::assembly::open(
        root,
        store,
        crate::assembly::ProviderWiring {
            targets: parts.targets,
            credential: parts.credential,
            secondary_credentials: parts.secondary_credentials,
            histories: Default::default(),
            endpoint: crate::providers::endpoint::LiveEndpoint::Production(
                grapt_provider::EndpointConfig::new(),
            ),
            limits: ProductionProviderLimits {
                connect: Duration::from_secs(3),
                response_head: Duration::from_secs(3),
                active_attempts: capacity,
                child_attempts: capacity,
            },
        },
        hub,
        plugins,
        mode,
    )?;
    binding
        .bind(crate::plugin_host::binding(&app))
        .map_err(|error| failure(error.to_string()))?;
    app._test_provider
        .set(server)
        .map_err(|_| failure("fixture server already attached".into()))?;
    Ok((app, driver))
}

fn ensure_service_configuration(root: &Path) -> std::io::Result<()> {
    use std::io::Write;
    match std::fs::OpenOptions::new().write(true).create_new(true).open(root.join("service.conf")) {
        Ok(mut file) => file.write_all(b"slot=product\ninstance=fixture\nenvironment=test\nversion=0.1.0\nserve_window_ms=1000\nprovider_mode=production\nprovider_connect_ms=3000\nprovider_response_head_ms=3000\nprovider_active_attempts=8\n"),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn provider_inputs(root: &Path) -> Result<grapt_platform::ProviderInputParts, String> {
    grapt_platform::PublishedConfig::load(root)
        .and_then(|config| config.ensure_connection_store())
        .map_err(|error| error.to_string())?;
    let store = grapt_connections::store::Store::open(root).map_err(|error| error.to_string())?;
    let records = store
        .load()
        .map_err(|error| error.to_string())?
        .ok_or("fixture connections absent")?;
    grapt_platform::PreparedProviderInputs::prepare_pending_connections(root, &records)
        .and_then(|inputs| inputs.into_components().map_err(Into::into))
        .map_err(|error| error.to_string())
}

/// The one resolved model target application fixtures run against.
pub(crate) fn target() -> Result<ResolvedModelTarget, String> {
    use grapt_types::*;
    let provider = ProviderId::new("fixture").ok_or("provider")?;
    let model = ModelId::new("fixture").ok_or("model")?;
    let catalog = ModelCatalog::load(
        ModelCatalogVersion::new("fixture").ok_or("catalog version")?,
        vec![ModelCatalogRecord::new(
            provider.clone(),
            model.clone(),
            BaseModelId::new("fixture").ok_or("base")?,
            ModelFamilyId::new("fixture").ok_or("family")?,
            None,
        )],
    )
    .ok_or("catalog")?;
    ModelRegistry::install(catalog)
        .issue(
            &provider,
            &model,
            None,
            RoutingRequest {
                route: ModelRouteId::new("fixture").ok_or("route")?,
                account: AccountId::new("fixture").ok_or("account")?,
                credential_version: CredentialVersion::new("fixture")
                    .ok_or("credential version")?,
                policy: PolicyVersion::new("fixture").ok_or("policy")?,
            },
        )
        .map_err(|error| format!("target: {error:?}"))
}

/// A scratch root that is its own Git repository, so repository discovery
/// inside a fixture never reaches the directories above it.
pub(crate) fn git_root(label: &str) -> Result<crate::tmp_guard::Dir, Box<dyn std::error::Error>> {
    let root = crate::tmp_guard::Dir::new(label)?;
    let initialized = std::process::Command::new("git")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .args(["init", "--quiet"])
        .arg(&root)
        .status()?;
    if !initialized.success() {
        return Err("fixture Git boundary could not be initialized".into());
    }
    Ok(root)
}
