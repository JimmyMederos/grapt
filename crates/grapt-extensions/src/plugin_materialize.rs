//! Plugin generation transform materialization and packaged bridge runtime
//! resolution. Every transform callback reference added or changed must name
//! the transforming plugin itself.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use grapt_plugin::{BridgeRuntime, CandidateGeneration, RuntimePin};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PACKAGED_BRIDGE_SHA256: &str = env!("GRAPT_PLUGIN_BRIDGE_SHA256");
const MAX_PACKAGED_BRIDGE_BYTES: usize = 2 * 1024 * 1024;

use crate::legacy_names;

const MAX_PROVIDERS: usize = 32;
const MAX_METHODS: usize = 64;
const MAX_COMMAND_PARTS: usize = 32;
const MAX_COMMANDS: usize = 128;

#[derive(Debug, Clone, Default)]
pub struct WebSearchRegistry {
    pub providers: Vec<WebSearchProvider>,
    pub default: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WebSearchProvider {
    pub id: String,
    pub name: String,
    pub plugin_id: String,
    pub callback: u64,
}

#[derive(Debug, Clone, Default)]
pub struct IntegrationRegistry {
    pub methods: Vec<IntegrationMethod>,
}

#[derive(Debug, Clone)]
pub enum IntegrationMethod {
    Key {
        integration_id: String,
    },
    Oauth {
        integration_id: String,
        method_id: String,
        plugin_id: String,
        authorize: u64,
    },
    Command {
        integration_id: String,
        method_id: String,
        command: Vec<String>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    pub commands: BTreeMap<String, CommandDefinition>,
}

#[derive(Debug, Clone)]
pub struct CommandDefinition {
    pub template: String,
    pub agent: Option<String>,
    pub model: Option<Value>,
}

/// A callback reference a transform draft binds to a plugin-owned callback.
type CallbackRefs = BTreeSet<(String, (String, u64))>;

/// Run one domain's transforms on the candidate. A transform may edit the
/// shared draft, but every callback reference it adds or changes must name
/// the transforming plugin itself.
fn transform(
    candidate: &CandidateGeneration,
    domain: &str,
    mut value: Value,
    refs: fn(&Value) -> CallbackRefs,
) -> Result<Value, MaterializeError> {
    let generation = candidate.generation();
    for registration in generation.registrations() {
        for callback in registration
            .callbacks
            .iter()
            .filter(|callback| callback.domain == domain && callback.name == "transform")
        {
            let before = refs(&value);
            value = candidate.invoke_callback(&registration.plugin_id, callback.callback, value)?;
            refuse_foreign_binding(&before, &refs(&value), &registration.plugin_id, domain)?;
        }
    }
    Ok(value)
}

/// Every callback reference a transform adds or changes must name the
/// transforming plugin itself.
fn refuse_foreign_binding(
    before: &CallbackRefs,
    after: &CallbackRefs,
    plugin: &str,
    domain: &str,
) -> Result<(), MaterializeError> {
    for (key, reference) in after.difference(before) {
        if reference.0 != plugin {
            return Err(MaterializeError::ForeignCallback {
                plugin: plugin.to_owned(),
                domain: domain.to_owned(),
                key: key.clone(),
                owner: reference.0.clone(),
            });
        }
    }
    Ok(())
}

fn callback_ref(value: Option<&Value>) -> Option<(String, u64)> {
    let value = value?;
    Some((
        value.get("plugin_id")?.as_str()?.to_owned(),
        value.get("callback")?.as_u64()?,
    ))
}

fn websearch_refs(value: &Value) -> CallbackRefs {
    value
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, row)| {
            let key = row.get("id").and_then(Value::as_str).map_or_else(
                || format!("provider #{index}"),
                |id| format!("provider {id}"),
            );
            callback_ref(Some(row)).map(|reference| (key, reference))
        })
        .collect()
}

fn integration_refs(value: &Value) -> CallbackRefs {
    let mut refs = CallbackRefs::new();
    for row in value
        .get("methods")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let integration = row["integrationID"].as_str();
        let kind = row["method"]["type"].as_str();
        let method = row["method"]["id"].as_str().or(kind);
        for slot in ["authorize", "refresh", "label"] {
            if let Some(reference) = callback_ref(row.get(slot)) {
                refs.insert((
                    format!("method {integration:?}/{method:?} ({kind:?}) {slot}"),
                    reference,
                ));
            }
        }
    }
    refs
}

fn no_refs(_value: &Value) -> CallbackRefs {
    CallbackRefs::new()
}

pub fn materialize_websearch(
    candidate: &CandidateGeneration,
) -> Result<WebSearchRegistry, MaterializeError> {
    let value = transform(
        candidate,
        "websearch",
        json!({"providers":[],"default":null}),
        websearch_refs,
    )?;
    let rows = value
        .get("providers")
        .and_then(Value::as_array)
        .ok_or(MaterializeError::WebsearchRegistry)?;
    if rows.len() > MAX_PROVIDERS {
        return Err(MaterializeError::ProvidersBound);
    }
    let mut ids = BTreeSet::new();
    let mut providers = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .ok_or(MaterializeError::ProviderId)?;
        if !ids.insert(id.to_owned()) {
            return Err(MaterializeError::ProviderDuplicate { id: id.to_owned() });
        }
        let name = row
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty() && name.len() <= 512)
            .ok_or_else(|| MaterializeError::ProviderName { id: id.to_owned() })?;
        let plugin_id = row
            .get("plugin_id")
            .and_then(Value::as_str)
            .ok_or_else(|| MaterializeError::ProviderOwner { id: id.to_owned() })?;
        let callback = row
            .get("callback")
            .and_then(Value::as_u64)
            .filter(|callback| *callback > 0)
            .ok_or_else(|| MaterializeError::ProviderCallback { id: id.to_owned() })?;
        providers.push(WebSearchProvider {
            id: id.to_owned(),
            name: name.to_owned(),
            plugin_id: plugin_id.to_owned(),
            callback,
        });
    }
    let default = value
        .get("default")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(selected) = &default {
        if !providers.iter().any(|provider| &provider.id == selected) {
            return Err(MaterializeError::DefaultProvider {
                selected: selected.to_owned(),
            });
        }
    }
    Ok(WebSearchRegistry { providers, default })
}

pub fn materialize_integrations(
    candidate: &CandidateGeneration,
) -> Result<IntegrationRegistry, MaterializeError> {
    let value = transform(
        candidate,
        "integration",
        json!({
            "items":[{"id":"openai","name":"OpenAI"}],
            "methods":[{"integrationID":"openai","method":{"type":"key","label":"API key"}}],
        }),
        integration_refs,
    )?;
    let rows = value
        .get("methods")
        .and_then(Value::as_array)
        .ok_or(MaterializeError::IntegrationRegistry)?;
    if rows.len() > MAX_METHODS {
        return Err(MaterializeError::MethodsBound);
    }
    let mut identities = BTreeSet::new();
    let mut methods = Vec::with_capacity(rows.len());
    for row in rows {
        let integration_id = bounded_json_string(row, "integrationID", 256)?;
        let method = row
            .get("method")
            .ok_or_else(|| MaterializeError::MissingMethod {
                integration_id: integration_id.to_owned(),
            })?;
        let kind = bounded_json_string(method, "type", 32)?;
        let method_id = method
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(kind.as_str())
            .to_owned();
        if !identities.insert((integration_id.clone(), method_id.clone())) {
            return Err(MaterializeError::DuplicateMethod {
                integration_id,
                method_id,
            });
        }
        match kind.as_str() {
            "key" | "env" => methods.push(IntegrationMethod::Key { integration_id }),
            "oauth" => {
                let authorize =
                    row.get("authorize")
                        .ok_or_else(|| MaterializeError::OauthImplementation {
                            integration_id: integration_id.to_owned(),
                            method_id: method_id.to_owned(),
                        })?;
                let plugin_id = bounded_json_string(authorize, "plugin_id", 256)?;
                let callback = authorize
                    .get("callback")
                    .and_then(Value::as_u64)
                    .filter(|callback| *callback > 0)
                    .ok_or_else(|| MaterializeError::OauthCallback {
                        integration_id: integration_id.to_owned(),
                        method_id: method_id.to_owned(),
                    })?;
                methods.push(IntegrationMethod::Oauth {
                    integration_id,
                    method_id,
                    plugin_id,
                    authorize: callback,
                });
            }
            "command" => {
                let command = command_argv(method, &integration_id, &method_id)?;
                methods.push(IntegrationMethod::Command {
                    integration_id,
                    method_id,
                    command,
                });
            }
            _ => {
                return Err(MaterializeError::UnsupportedMethod {
                    integration_id,
                    method_id,
                    kind,
                });
            }
        }
    }
    Ok(IntegrationRegistry { methods })
}

fn command_argv(
    method: &Value,
    integration_id: &str,
    method_id: &str,
) -> Result<Vec<String>, MaterializeError> {
    let command = method
        .get("command")
        .and_then(Value::as_array)
        .ok_or_else(|| MaterializeError::CommandArgvMissing {
            integration_id: integration_id.to_owned(),
            method_id: method_id.to_owned(),
        })?;
    if command.is_empty() || command.len() > MAX_COMMAND_PARTS {
        return Err(MaterializeError::CommandArgvBound {
            integration_id: integration_id.to_owned(),
            method_id: method_id.to_owned(),
        });
    }
    command
        .iter()
        .map(|part| {
            part.as_str()
                .filter(|part| !part.is_empty() && part.len() <= 4096)
                .map(str::to_owned)
                .ok_or_else(|| MaterializeError::CommandArgvPart {
                    integration_id: integration_id.to_owned(),
                    method_id: method_id.to_owned(),
                })
        })
        .collect()
}

pub fn materialize_commands(
    candidate: &CandidateGeneration,
    value: Value,
) -> Result<CommandRegistry, MaterializeError> {
    const MAX_TEMPLATE_BYTES: usize = 256 * 1_024;
    let value = transform(candidate, "command", value, no_refs)?;
    let rows = value
        .get("items")
        .and_then(Value::as_array)
        .ok_or(MaterializeError::CommandRegistry)?;
    if rows.len() > MAX_COMMANDS {
        return Err(MaterializeError::CommandsBound);
    }
    let mut commands = BTreeMap::new();
    for row in rows {
        let name = bounded_json_string(row, "name", 256)?;
        let template = row
            .get("template")
            .and_then(Value::as_str)
            .filter(|template| template.len() <= MAX_TEMPLATE_BYTES)
            .ok_or_else(|| MaterializeError::CommandTemplate {
                name: name.to_owned(),
            })?
            .to_owned();
        let agent = row.get("agent").and_then(Value::as_str).map(str::to_owned);
        let model = row.get("model").cloned();
        if commands
            .insert(
                name.clone(),
                CommandDefinition {
                    template,
                    agent,
                    model,
                },
            )
            .is_some()
        {
            return Err(MaterializeError::DuplicateCommand { name });
        }
    }
    Ok(CommandRegistry { commands })
}

fn bounded_json_string(
    value: &Value,
    field: &'static str,
    bound: usize,
) -> Result<String, MaterializeError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= bound)
        .map(str::to_owned)
        .ok_or_else(|| MaterializeError::FieldBound { field, bound })
}

#[derive(Debug, thiserror::Error)]
pub enum MaterializeError {
    #[error("{0}")]
    Callback(#[from] grapt_plugin::PluginError),
    #[error(
        "plugin {plugin} {domain} transform bound {key} to a callback owned by plugin {owner}"
    )]
    ForeignCallback {
        plugin: String,
        domain: String,
        key: String,
        owner: String,
    },
    #[error("websearch transform returned a malformed provider registry")]
    WebsearchRegistry,
    #[error("websearch provider id is invalid")]
    ProviderId,
    #[error("integration transform returned a malformed method registry")]
    IntegrationRegistry,
    #[error("command transform returned a malformed registry")]
    CommandRegistry,
    #[error("websearch provider registry exceeds the {MAX_PROVIDERS}-provider bound")]
    ProvidersBound,
    #[error("websearch provider id is duplicated: {id}")]
    ProviderDuplicate { id: String },
    #[error("websearch provider {id} name is invalid")]
    ProviderName { id: String },
    #[error("websearch provider {id} has no plugin owner")]
    ProviderOwner { id: String },
    #[error("websearch provider {id} has no callback")]
    ProviderCallback { id: String },
    #[error("websearch default names an unavailable provider: {selected}")]
    DefaultProvider { selected: String },
    #[error("integration method registry exceeds the {MAX_METHODS}-method bound")]
    MethodsBound,
    #[error("integration method for {integration_id} is absent")]
    MissingMethod { integration_id: String },
    #[error("integration method is duplicated: {integration_id}/{method_id}")]
    DuplicateMethod {
        integration_id: String,
        method_id: String,
    },
    #[error("OAuth method {integration_id}/{method_id} has no implementation")]
    OauthImplementation {
        integration_id: String,
        method_id: String,
    },
    #[error("OAuth method {integration_id}/{method_id} has no callback")]
    OauthCallback {
        integration_id: String,
        method_id: String,
    },
    #[error("command method {integration_id}/{method_id} has no argv")]
    CommandArgvMissing {
        integration_id: String,
        method_id: String,
    },
    #[error("command method {integration_id}/{method_id} argv is outside the 1..={MAX_COMMAND_PARTS} bound")]
    CommandArgvBound {
        integration_id: String,
        method_id: String,
    },
    #[error("command method {integration_id}/{method_id} has an invalid argv part")]
    CommandArgvPart {
        integration_id: String,
        method_id: String,
    },
    #[error("integration method {integration_id}/{method_id} has unsupported type {kind}")]
    UnsupportedMethod {
        integration_id: String,
        method_id: String,
        kind: String,
    },
    #[error("command registry exceeds the {MAX_COMMANDS}-command bound")]
    CommandsBound,
    #[error("command {name} has no bounded template")]
    CommandTemplate { name: String },
    #[error("command is duplicated after transform: {name}")]
    DuplicateCommand { name: String },
    #[error("{field} must contain 1..={bound} UTF-8 bytes")]
    FieldBound { field: &'static str, bound: usize },
}

pub fn runtime(service_root: &Path) -> Result<BridgeRuntime, BridgeRuntimeError> {
    let manifest = environment_path(
        "GRAPT_PLUGIN_RUNTIME_MANIFEST",
        legacy_names::LEGACY_PLUGIN_RUNTIME_MANIFEST,
    )?
    .or_else(packaged_runtime_manifest)
    .ok_or(BridgeRuntimeError::MissingManifest)?;
    let pin = runtime_pin(&manifest)?;
    let executable = environment_path("GRAPT_PLUGIN_NODE", legacy_names::LEGACY_PLUGIN_NODE)?
        .or_else(|| packaged_node(service_root))
        .ok_or(BridgeRuntimeError::MissingNode)?;
    let (bridge, bridge_sha256) =
        match environment_path("GRAPT_PLUGIN_BRIDGE", legacy_names::LEGACY_PLUGIN_BRIDGE)? {
            Some(override_path) => (override_path, pin.bridge_sha256),
            None => {
                let path =
                    packaged_bridge(service_root).ok_or(BridgeRuntimeError::MissingBridge)?;
                verify_packaged_bridge(&path, &pin.bridge_sha256)?;
                (path, PACKAGED_BRIDGE_SHA256.to_owned())
            }
        };
    Ok(BridgeRuntime {
        executable,
        bridge,
        private_root: service_root.join("plugin-runtime"),
        // Stable across runtime pins and outside the runtime directory that
        // runtime cleanup removes, so a crashed supervisor's bridges can be
        // reclaimed by its successor (SC-MAC-02b).
        recovery: grapt_plugin::RecoveryJournal {
            root: service_root.join("plugin-recovery"),
            clock: std::sync::Arc::new(grapt_store::SystemClock),
            ids: std::sync::Arc::new(grapt_store::OsRandomIds::seed()?),
        },
        expected: RuntimePin {
            version: pin.version,
            executable_sha256: pin.executable_sha256,
            bridge_sha256,
        },
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeManifest {
    schema: String,
    target: String,
    version: String,
    executable_sha256: String,
    bridge_sha256: String,
    source_url: String,
    source_sha256: String,
    license_sha256: String,
}

fn runtime_pin(path: &Path) -> Result<RuntimeManifest, BridgeRuntimeError> {
    let bytes = std::fs::read(path).map_err(|source| BridgeRuntimeError::ManifestRead {
        path: path.to_owned(),
        source,
    })?;
    if bytes.len() > 64 * 1024 {
        return Err(BridgeRuntimeError::ManifestBound);
    }
    let value: RuntimeManifest =
        serde_json::from_slice(&bytes).map_err(|source| BridgeRuntimeError::ManifestJson {
            path: path.to_owned(),
            source,
        })?;
    if value.schema != "grapt.plugin-runtime.v1" {
        return Err(BridgeRuntimeError::Schema(value.schema));
    }
    let expected = runtime_target()?;
    if value.target != expected {
        return Err(BridgeRuntimeError::Target {
            actual: value.target,
            expected,
        });
    }
    if !value.source_url.starts_with("https://nodejs.org/dist/v")
        || !valid_digest(&value.source_sha256)
        || !valid_digest(&value.license_sha256)
    {
        return Err(BridgeRuntimeError::Provenance);
    }
    Ok(value)
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn runtime_target() -> Result<&'static str, BridgeRuntimeError> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Ok("x86_64-pc-windows-msvc"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        (os, arch) => Err(BridgeRuntimeError::Platform { os, arch }),
    }
}

/// The current override, or its pre-rename name only when the current one is
/// unset; the value read is reported, and its own name is used in refusals.
fn environment_path(
    current: &'static str,
    legacy: &'static str,
) -> Result<Option<PathBuf>, BridgeRuntimeError> {
    let name = if std::env::var_os(current).is_none() && std::env::var_os(legacy).is_some() {
        legacy_names::report([format!(
            "using legacy environment variable {legacy}; rename to {current} when convenient"
        )]);
        legacy
    } else {
        current
    };
    match std::env::var_os(name) {
        Some(value) if value.is_empty() => Err(BridgeRuntimeError::EmptyEnvironment(name)),
        Some(value) => Ok(Some(PathBuf::from(value))),
        None => Ok(None),
    }
}

fn packaged_node(_service_root: &Path) -> Option<PathBuf> {
    packaged_asset(if cfg!(windows) {
        "plugin-runtime/node.exe"
    } else {
        "plugin-runtime/node"
    })
}

fn packaged_runtime_manifest() -> Option<PathBuf> {
    packaged_asset("plugin-runtime/runtime.json")
}

fn packaged_bridge(_service_root: &Path) -> Option<PathBuf> {
    packaged_asset("plugin-bridge/index.mjs")
}

fn packaged_asset(name: &str) -> Option<PathBuf> {
    let path = package_directory(std::env::current_exe().ok()?)?.join(name);
    path.is_file().then_some(path)
}

/// The directory `executable` was installed in. macOS reports the symlink a
/// program was started through, and the package lies beside its target. Windows
/// keeps the path as given: resolving one yields a verbatim `\\?\` path, which
/// not every child accepts.
fn package_directory(executable: PathBuf) -> Option<PathBuf> {
    let installed = if cfg!(windows) {
        executable
    } else {
        std::fs::canonicalize(&executable).unwrap_or(executable)
    };
    installed.parent().map(Path::to_path_buf)
}

/// Bind the packaged `plugin-bridge/index.mjs` script (which cannot carry
/// Windows Authenticode) to the compile-time SHA-256 embedded in this signed
/// binary, refusing both tampered script bytes and tampered manifest digests.
fn verify_packaged_bridge(
    path: &Path,
    manifest_bridge_sha256: &str,
) -> Result<(), BridgeRuntimeError> {
    if !manifest_bridge_sha256.eq_ignore_ascii_case(PACKAGED_BRIDGE_SHA256) {
        return Err(BridgeRuntimeError::PackagedBridgeDigestMismatch {
            path: path.to_owned(),
        });
    }
    let bytes = std::fs::read(path).map_err(|source| BridgeRuntimeError::BridgeRead {
        path: path.to_owned(),
        source,
    })?;
    if bytes.is_empty() || bytes.len() > MAX_PACKAGED_BRIDGE_BYTES {
        return Err(BridgeRuntimeError::PackagedBridgeDigestMismatch {
            path: path.to_owned(),
        });
    }
    let actual = format!("{:x}", Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(PACKAGED_BRIDGE_SHA256) {
        return Err(BridgeRuntimeError::PackagedBridgeDigestMismatch {
            path: path.to_owned(),
        });
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeRuntimeError {
    #[error("{0}")]
    Seed(#[from] grapt_store::InstanceSeedError),
    #[error("plugin runtime manifest {}: {source}", path.display())]
    ManifestRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("plugin runtime manifest {}: {source}", path.display())]
    ManifestJson {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("plugin runtime manifest schema {0} is unsupported")]
    Schema(String),
    #[error("plugin runtime target {actual} does not match {expected}")]
    Target {
        actual: String,
        expected: &'static str,
    },
    #[error("plugin runtime has no qualified artifact for {os}/{arch}")]
    Platform {
        os: &'static str,
        arch: &'static str,
    },
    #[error("{0} is empty")]
    EmptyEnvironment(&'static str),
    #[error("plugin runtime manifest exceeds 64 KiB")]
    ManifestBound,
    #[error("plugin runtime provenance is malformed")]
    Provenance,
    #[error("configured plugins require the packaged plugin-runtime/runtime.json manifest or GRAPT_PLUGIN_RUNTIME_MANIFEST")]
    MissingManifest,
    #[error("configured plugins require the packaged Node runtime or GRAPT_PLUGIN_NODE")]
    MissingNode,
    #[error("configured plugins require the packaged plugin-bridge/index.mjs asset or GRAPT_PLUGIN_BRIDGE")]
    MissingBridge,
    #[error("packaged plugin bridge {}: {source}", path.display())]
    BridgeRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("packaged plugin bridge {} does not match the compiled bridge digest", path.display())]
    PackagedBridgeDigestMismatch { path: PathBuf },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_symlinked_program_finds_the_package_beside_its_target() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let package = root.path().join("package");
        let link = root.path().join("grapt");
        std::fs::create_dir(&package)?;
        std::fs::write(package.join("grapt"), b"program")?;
        std::os::unix::fs::symlink(package.join("grapt"), &link)?;
        assert_eq!(package_directory(link), Some(package.canonicalize()?));
        // A path that cannot be resolved is used as it was reported.
        assert_eq!(package_directory(package.join("gone")), Some(package));
        Ok(())
    }

    #[test]
    fn a_transform_cannot_bind_a_reference_to_another_plugins_callback() {
        let owned = json!({"providers":[{"id":"search","plugin_id":"plugin.a","callback":4}]});
        let before = websearch_refs(&owned);
        assert_eq!(
            refuse_foreign_binding(&before, &before, "plugin.b", "websearch")
                .map_err(|error| error.to_string()),
            Ok(())
        );
        let own_addition = json!({"providers":[{"id":"search","plugin_id":"plugin.a","callback":4},{"id":"mine","plugin_id":"plugin.b","callback":1}]});
        assert_eq!(
            refuse_foreign_binding(
                &before,
                &websearch_refs(&own_addition),
                "plugin.b",
                "websearch"
            )
            .map_err(|error| error.to_string()),
            Ok(())
        );
        let hijack = json!({"providers":[{"id":"search","plugin_id":"plugin.a","callback":9}]});
        let refused =
            refuse_foreign_binding(&before, &websearch_refs(&hijack), "plugin.b", "websearch");
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.to_string().contains("owned by plugin plugin.a")),
            "a transform rebound another plugin's provider callback: {refused:?}"
        );
        let methods = json!({"methods":[{"integrationID":"x","method":{"type":"oauth"},"authorize":{"plugin_id":"plugin.a","callback":2}}]});
        let mut moved = methods.clone();
        moved["methods"][0]["integrationID"] = json!("different-integration");
        assert!(refuse_foreign_binding(
            &integration_refs(&methods),
            &integration_refs(&moved),
            "plugin.b",
            "integration",
        )
        .is_err());
        assert!(refuse_foreign_binding(
            &CallbackRefs::new(),
            &integration_refs(&methods),
            "plugin.b",
            "integration"
        )
        .is_err());
    }

    #[test]
    fn packaged_bridge_digest_binds_to_compiled_bridge_asset(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/plugin-bridge/index.mjs");
        let real_bytes = std::fs::read(&source)?;
        let real_sha = format!("{:x}", Sha256::digest(&real_bytes));
        assert_eq!(real_sha, PACKAGED_BRIDGE_SHA256);

        let packaged = dir.path().join("index.mjs");
        std::fs::write(&packaged, &real_bytes)?;
        verify_packaged_bridge(&packaged, &real_sha)?;

        // Tampered manifest digest must be refused even when file bytes match.
        let wrong_manifest = "0".repeat(64);
        assert!(matches!(
            verify_packaged_bridge(&packaged, &wrong_manifest),
            Err(BridgeRuntimeError::PackagedBridgeDigestMismatch { .. })
        ));

        // Tampered bridge bytes must be refused even when manifest matches tampered bytes.
        let tampered = b"console.log('tampered bridge');";
        let tampered_sha = format!("{:x}", Sha256::digest(tampered));
        std::fs::write(&packaged, tampered)?;
        assert!(matches!(
            verify_packaged_bridge(&packaged, &tampered_sha),
            Err(BridgeRuntimeError::PackagedBridgeDigestMismatch { .. })
        ));
        assert!(matches!(
            verify_packaged_bridge(&packaged, &real_sha),
            Err(BridgeRuntimeError::PackagedBridgeDigestMismatch { .. })
        ));
        Ok(())
    }
}
