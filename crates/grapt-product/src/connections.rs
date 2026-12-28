//! Connection catalogs reflect the capabilities actually composed by this
//! product. Declaring an MCP server does not establish a transport.

use serde_json::{json, Value};
use std::collections::BTreeMap;

use grapt_extensions::config_json;
use grapt_extensions::mcp::{Declaration, McpTimeouts};
#[cfg(test)]
use grapt_extensions::CatalogEnvironment;
use grapt_extensions::CatalogSources;
pub(crate) use grapt_mcp::host::declaration::runtime_declaration;

pub(crate) mod project_approval;

const STATEENGINE: &str = "stateengine";
const SERVER_LIMIT: usize = 256;

type Resolver = fn() -> Option<std::path::PathBuf>;
static STATEENGINE_RESOLVER: std::sync::OnceLock<Resolver> = std::sync::OnceLock::new();

/// The unified executable owns installation selection and its lease. Register
/// its lookup at entry without touching the installation or starting a process.
pub fn install_stateengine_resolver(resolve: Resolver) {
    STATEENGINE_RESOLVER.get_or_init(|| resolve);
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum McpDocumentError {
    #[error("{0}")]
    ConfigJson(#[from] grapt_extensions::CatalogError),
    #[error("MCP declarations must be an object")]
    DeclarationsNotObject,
    #[error("MCP server name is invalid")]
    InvalidServerName,
    #[error("MCP server declaration must be an object")]
    ServerDeclarationNotObject,
    #[error("MCP catalog exceeds 256 servers")]
    TooManyServers,
    #[error("`servers` names a server declaration here, but at the top of `mcp` it is the documented map of servers. Move that declaration to `mcp.servers.servers`, or rename it.")]
    AmbiguousServersDeclaration,
    #[error("the MCP configuration declares `servers` or `timeout`, so it is read in the documented shape `mcp: {{ servers, timeout }}`; move `{0}` under `mcp.servers`")]
    MisplacedTopLevelKey(String),
    #[error("{0}")]
    GlobalTimeout(#[from] grapt_mcp::host::timeouts::TimeoutError),
    #[error("MCP `servers` must be an object of server declarations")]
    ServersNotObject,
    #[error("MCP {0} must be boolean")]
    FlagNotBoolean(&'static str),
    #[error("{0}")]
    Declaration(#[from] grapt_mcp::host::declaration::DeclarationError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum McpSnapshotError {
    #[error("{0}")]
    Roots(#[from] grapt_extensions::mcp::roots::RootConfigurationError),
    #[error("{0}")]
    Approval(#[from] project_approval::ProjectApprovalError),
    #[error("{}", grapt_extensions::refusal_text(&cause.to_string(), std::path::Path::new(source)))]
    Document {
        source: String,
        #[source]
        cause: McpDocumentError,
    },
    #[error("MCP inspection server name is unreadable")]
    UnreadableInspectionServerName,
}

/// The document class a declared server came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigScope {
    User,
    Project,
}

fn scope_of(origin: grapt_plugin::PluginOrigin) -> ConfigScope {
    if grapt_extensions::user_owned(origin) {
        ConfigScope::User
    } else {
        ConfigScope::Project
    }
}

pub(crate) struct McpSnapshot {
    pub(crate) roots: grapt_extensions::mcp::roots::Config,
    /// Only this exact launch gets the built-in Atlas tool name. An explicit
    /// config or runtime replacement keeps ordinary MCP qualification.
    pub(crate) bundled_stateengine: Option<Declaration>,
    pub(crate) declared: BTreeMap<String, Declaration>,
    /// Document scope per declared name, filled lockstep with `declared`.
    pub(crate) scope: BTreeMap<String, ConfigScope>,
    pub(crate) codemode_servers: std::collections::BTreeSet<String>,
    /// Project declarations without matching user approval. They cannot start
    /// a process or contact a remote service; each is reported to the Session.
    pub(crate) blocked: Vec<String>,
    pub(crate) project_servers: BTreeMap<String, project_approval::ProjectServer>,
}

/// One declared server whose own declaration refused. Discovery reports it
/// against its name while every other server still loads.
pub(crate) struct InvalidServer {
    pub(crate) name: String,
    pub(crate) refusal: McpSnapshotError,
}

/// Why a [`McpSnapshot::blocked`] server was not started, as the Session's
/// MCP notice reason.
pub(crate) const PROJECT_LOCAL_BLOCKED: &str =
    "MCP servers from project config require approval; use /mcp approve <server> or add them to your user config";

/// Each declared server's fields, the origin of the document that declared
/// it, and that document's index.
type RawDeclarations = BTreeMap<
    String,
    (
        serde_json::Map<String, Value>,
        grapt_plugin::PluginOrigin,
        usize,
    ),
>;

/// Read one document's `mcp` node into `declarations`, layering its global
/// timeouts over `global`.
fn read_document(
    document: &grapt_extensions::CatalogDocument,
    index: usize,
    declarations: &mut RawDeclarations,
    global: &mut McpTimeouts,
) -> Result<(), McpDocumentError> {
    let Some(config) = document.value.get("mcp") else {
        return Ok(());
    };
    let config = config_json(config.value())?;
    let config = config
        .as_object()
        .ok_or(McpDocumentError::DeclarationsNotObject)?;
    let Some(servers) = server_map(config, global)? else {
        return Ok(());
    };
    for (name, value) in servers {
        if name.is_empty() || name.len() > 1024 {
            return Err(McpDocumentError::InvalidServerName);
        }
        // A repository cannot displace a user opt-out or a Session's
        // verified seat binding, even if it is read later.
        if name == STATEENGINE
            && !grapt_extensions::user_owned(document.origin)
            && declarations
                .get(name)
                .is_some_and(|(_, origin, _)| grapt_extensions::user_owned(*origin))
        {
            continue;
        }
        let fields = value
            .as_object()
            .ok_or(McpDocumentError::ServerDeclarationNotObject)?;
        // A LATER DOCUMENT REPLACES THE WHOLE DECLARATION, it does not
        // merge into it. The oracle does `runtime.set(name, {...server})`
        // (mcp/index.ts:235-238): only the GLOBAL timeout phases are
        // merged, and then only under that one selected server.
        //
        // Merging per key, which this did, is not a smaller difference
        // than it sounds. A server declared in a user document with an
        // `environment` and a `cwd`, then REDECLARED in a project
        // document with only a `command`, kept the first document's
        // environment and directory: a replacement declaration silently
        // carrying the credentials and working directory it was
        // written to replace.
        declarations.insert(name.clone(), (fields.clone(), document.origin, index));
        if declarations.len() > SERVER_LIMIT {
            return Err(McpDocumentError::TooManyServers);
        }
    }
    Ok(())
}

/// The server map an `mcp` node declares, or `None` when the documented shape
/// carries no `servers`.
fn server_map<'c>(
    config: &'c serde_json::Map<String, Value>,
    global: &mut McpTimeouts,
) -> Result<Option<&'c serde_json::Map<String, Value>>, McpDocumentError> {
    // WHICH SHAPE IS THIS `mcp` NODE?
    //
    // The frozen contract (the oracle's `mcp.ts`) is
    // `mcp: { timeout?, servers? }`. This product read `mcp` as the
    // server map DIRECTLY, so a config written to the documented shape
    // was taken as two servers named `servers` and `timeout`, both
    // failing for declaring no type -- following the documentation
    // produced an error blaming the user's server names.
    //
    // THE RULE READS THE VALUE, NOT JUST THE KEY. Keying on presence
    // alone left the ambiguous case unreachable: a flat server called
    // `servers` also made the key present, so it silently took the
    // nested path and the guard written for it could never fire. A
    // server declaration names its `type`; a server MAP does not.
    // That is the discriminator, and the one genuinely ambiguous
    // arrangement is refused below naming where to move it.
    let servers_value = config.get("servers");
    // A DECLARATION'S `type` IS A STRING; A SERVER MAP'S `type` ENTRY
    // IS A DECLARATION OBJECT. Testing for the KEY alone reserved the
    // name: `servers: { type: { type: "local", ... } }` is a perfectly
    // valid server called `type` -- the frozen `Schema.Record` admits
    // any name -- and it was refused as though `servers` were itself a
    // declaration.
    let servers_is_a_declaration = servers_value
        .and_then(Value::as_object)
        .and_then(|fields| fields.get("type"))
        .is_some_and(Value::is_string);
    if servers_is_a_declaration {
        return Err(McpDocumentError::AmbiguousServersDeclaration);
    }
    let oracle_shape = servers_value.is_some() || config.contains_key("timeout");
    if oracle_shape {
        for key in config.keys() {
            if key != "servers" && key != "timeout" {
                return Err(McpDocumentError::MisplacedTopLevelKey(key.clone()));
            }
        }
        if let Some(fields) = config.get("timeout") {
            *global = McpTimeouts::layer(*global, fields, "the global MCP")?;
        }
    }
    let servers = if oracle_shape {
        match servers_value {
            Some(value) => value
                .as_object()
                .ok_or(McpDocumentError::ServersNotObject)?,
            None => return Ok(None),
        }
    } else {
        config
    };
    Ok(Some(servers))
}

/// Declarations admitted so far, with the document scope, code-mode and
/// project-blocked state of each.
#[derive(Default)]
struct Admitted {
    declared: BTreeMap<String, Declaration>,
    scope: BTreeMap<String, ConfigScope>,
    codemode_servers: std::collections::BTreeSet<String>,
    blocked: Vec<String>,
}

/// The server needs the same user directories as the shared host. Keep
/// MCP's cleared environment for everything else, including seat identity.
fn stateengine(location: &str, resolver: Resolver) -> Option<Declaration> {
    let path = crate::commit_executor::blocking(resolver)?;
    let program = path.to_str().filter(|_| path.is_absolute())?;
    let directories = if cfg!(windows) {
        ["USERPROFILE", "LOCALAPPDATA", "APPDATA"]
    } else {
        ["HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR"]
    };
    let environment = directories
        .into_iter()
        .filter_map(|key| {
            let value = std::env::var(key).ok()?;
            std::path::Path::new(&value)
                .is_absolute()
                .then(|| (key.to_owned(), value))
        })
        .collect();
    Some(Declaration::Local {
        command: vec![program.into(), "mcp".into(), "--stdio".into()],
        cwd: location.into(),
        environment,
        timeouts: McpTimeouts::default(),
    })
}

impl Admitted {
    fn admit(
        &mut self,
        location: &str,
        name: String,
        fields: &serde_json::Map<String, Value>,
        origin: grapt_plugin::PluginOrigin,
        approved: bool,
        global: McpTimeouts,
    ) -> Result<(), McpDocumentError> {
        let flag = |key: &'static str| -> Result<Option<bool>, McpDocumentError> {
            fields
                .get(key)
                .map(|value| value.as_bool().ok_or(McpDocumentError::FlagNotBoolean(key)))
                .transpose()
        };
        let disabled = flag("disabled")?.unwrap_or(false) || flag("enabled")? == Some(false);
        if disabled && name == STATEENGINE && !grapt_extensions::user_owned(origin) && !approved {
            self.blocked.push(name);
            return Ok(());
        }
        if disabled {
            self.scope.insert(name.clone(), scope_of(origin));
            self.declared.insert(name, Declaration::Disabled);
            return Ok(());
        }
        let declaration =
            grapt_mcp::host::declaration::configured_declaration(location, &name, fields, global)?;
        // Validated like any other, then not started when a project
        // declared it: a malformed one still refuses.
        if !matches!(declaration, Declaration::Disabled)
            && !grapt_extensions::user_owned(origin)
            && !approved
        {
            self.codemode_servers.remove(&name);
            self.blocked.push(name);
            return Ok(());
        }
        // Keep initial MCP schemas behind the fixed discovery shell.
        // An explicit false retains the user's direct-tool opt-out.
        if flag("codemode")?.unwrap_or(true) {
            self.codemode_servers.insert(name.clone());
        }
        self.scope.insert(name.clone(), scope_of(origin));
        self.declared.insert(name, declaration);
        Ok(())
    }
}

impl McpSnapshot {
    /// Every declaration must be valid: configuration edits, approvals and
    /// content requests refuse on the first server that does not read.
    pub(crate) fn read(sources: &CatalogSources, location: &str) -> Result<Self, McpSnapshotError> {
        Self::strict(Self::read_isolated(sources, location)?)
    }

    /// Volatile preflight checks only configuration the caller supplied.
    pub(crate) fn read_explicit(
        sources: &CatalogSources,
        location: &str,
    ) -> Result<Self, McpSnapshotError> {
        Self::strict(Self::read_with(sources, location, None)?)
    }

    fn strict((snapshot, invalid): (Self, Vec<InvalidServer>)) -> Result<Self, McpSnapshotError> {
        match invalid.into_iter().next() {
            Some(server) => Err(server.refusal),
            None => Ok(snapshot),
        }
    }

    /// Discovery's reading: a server whose own declaration refuses is returned
    /// beside the snapshot, so it cannot take every healthy server with it.
    /// A document that cannot be read at all still refuses the whole read.
    pub(crate) fn read_isolated(
        sources: &CatalogSources,
        location: &str,
    ) -> Result<(Self, Vec<InvalidServer>), McpSnapshotError> {
        Self::read_with(sources, location, STATEENGINE_RESOLVER.get().copied())
    }

    fn read_with(
        sources: &CatalogSources,
        location: &str,
        resolver: Option<Resolver>,
    ) -> Result<(Self, Vec<InvalidServer>), McpSnapshotError> {
        let roots = grapt_extensions::mcp::roots::read_config(sources, location)?;
        // Each declaration keeps the document that made it, so a refusal names
        // that document: the one a user must edit, not merely the first one
        // that mentions MCP.
        let mut declarations = RawDeclarations::new();
        // Global phase budgets, later documents overriding earlier ones, exactly
        // as the oracle's `Object.assign` over its document list does.
        let mut global = McpTimeouts::default();
        for (index, document) in sources.documents.iter().enumerate() {
            read_document(document, index, &mut declarations, &mut global).map_err(|cause| {
                McpSnapshotError::Document {
                    source: document.source.clone(),
                    cause,
                }
            })?;
        }
        let mut admitted = Admitted::default();
        let approvals = project_approval::Approvals::read(sources, location)?;
        let mut project_servers = BTreeMap::new();
        let mut invalid = Vec::new();
        let user_stateengine = declarations
            .get(STATEENGINE)
            .is_some_and(|(_, origin, _)| grapt_extensions::user_owned(*origin));
        let room = declarations.len() < SERVER_LIMIT || declarations.contains_key(STATEENGINE);
        for (name, (mut fields, origin, index)) in declarations {
            let source = &sources.documents[index].source;
            let mut admit = || -> Result<(), McpSnapshotError> {
                let approved = if !grapt_extensions::user_owned(origin) {
                    let mut preview =
                        project_approval::preview(location, source, &name, &fields, global)?;
                    let enabled = approvals.enabled(&name, &preview.fingerprint);
                    preview.approved = enabled.is_some();
                    project_servers.insert(name.clone(), preview);
                    if let Some(enabled) = enabled {
                        fields.insert("disabled".into(), Value::Bool(!enabled));
                        fields.remove("enabled");
                    }
                    enabled.is_some()
                } else {
                    false
                };
                admitted
                    .admit(location, name.clone(), &fields, origin, approved, global)
                    .map_err(|cause| McpSnapshotError::Document {
                        source: source.clone(),
                        cause,
                    })
            };
            if let Err(refusal) = admit() {
                invalid.push(InvalidServer { name, refusal });
            }
        }
        // Never rescue a malformed user override with an unintended launch.
        // Approved project declarations (including revocations of enablement)
        // already occupy their slot. Blocked previews stay visible alongside
        // the trusted default, but contribute no command, flags or environment.
        let bundled_stateengine =
            if room && !user_stateengine && !admitted.declared.contains_key(STATEENGINE) {
                resolver.and_then(|resolve| stateengine(location, resolve))
            } else {
                None
            };
        if let Some(default) = &bundled_stateengine {
            // Only this implicit declaration bypasses CodeMode discovery.
            admitted.scope.insert(STATEENGINE.into(), ConfigScope::User);
            admitted
                .declared
                .insert(STATEENGINE.into(), default.clone());
        }
        let Admitted {
            declared,
            scope,
            codemode_servers,
            blocked,
        } = admitted;
        Ok((
            Self {
                roots,
                bundled_stateengine,
                declared,
                scope,
                codemode_servers,
                blocked,
                project_servers,
            },
            invalid,
        ))
    }

    pub(crate) async fn prepare_roots(
        &self,
        registry: &grapt_extensions::mcp::McpRegistry,
        key: &str,
        revision: grapt_extensions::mcp::roots::Revision,
    ) -> Result<(), grapt_extensions::mcp::roots::RootAuthorityError> {
        registry
            .configure_roots(key, &self.roots, &self.declared, revision)
            .await
    }

    /// Start what `edit` registered for one Session, with what it configures.
    pub(crate) async fn start_registered(
        &self,
        registry: &grapt_extensions::mcp::McpRegistry,
        (key, directory): (&str, &str),
        edit: Option<&grapt_extensions::mcp::RuntimeEdit>,
        revision: grapt_extensions::mcp::roots::Revision,
    ) -> Result<(), grapt_extensions::mcp::roots::RootAuthorityError> {
        registry
            .start_registered(key, edit, directory, &self.roots, &self.declared, revision)
            .await
    }

    /// Configuration-only rows: name, document scope and disabled state.
    /// Reads no registry, so nothing is started and no transport status is
    /// invented.
    pub(crate) fn configuration_rows(&self) -> Vec<Value> {
        self.declared
            .iter()
            .map(|(name, declaration)| {
                debug_assert!(
                    self.scope.contains_key(name),
                    "scope is filled lockstep with declared"
                );
                let scope = match self.scope.get(name) {
                    Some(ConfigScope::User) => "user",
                    _ => "project",
                };
                json!({
                    "name": name,
                    "scope": scope,
                    "disabled": matches!(declaration, Declaration::Disabled),
                })
            })
            .collect()
    }

    /// Project the live registry's truth into the retained status shape.
    ///
    /// The frozen status union has connected, pending, disabled, failed,
    /// needs_auth and needs_client_registration — it has no "timed out". So a
    /// timeout and a hangup both carry the `failed` status, and the reason
    /// they are still distinguishable is the `error` string, which names which
    /// one happened. Collapsing them into one message is what would make an
    /// operator unable to tell a slow server from a misconfigured one.
    pub(crate) fn servers(
        &self,
        entries: &BTreeMap<String, grapt_extensions::mcp::ServerEntry>,
    ) -> Vec<Value> {
        // Keep the retained response closed. The separate native inspection
        // response carries tool names and omission reasons.
        let mut rows = entries
            .iter()
            .map(|(name, entry)| {
                let status = match entry.status_label() {
                    "disabled" => json!({"status":"disabled"}),
                    "connected" => json!({"status":"connected"}),
                    label => json!({
                        "status":"failed",
                        "error": format!(
                            "The configured MCP server is {label}: {}.",
                            entry.detail()
                        ),
                    }),
                };
                json!({"name":name, "status":status})
            })
            .collect::<Vec<_>>();
        rows.extend(self.blocked.iter().filter(|name| !entries.contains_key(*name)).map(|name|
            json!({"name":name,"status":{"status":"failed","error":PROJECT_LOCAL_BLOCKED}})
        ));
        rows
    }

    pub(crate) fn inspection(
        &self,
        entries: &BTreeMap<String, grapt_extensions::mcp::ServerEntry>,
    ) -> Result<Vec<Value>, McpSnapshotError> {
        let builtins = grapt_extensions::tool_names::BUILTIN_TOOL_NAMES;
        let published = if let Some(default) = &self.bundled_stateengine {
            grapt_extensions::mcp::tool_definitions_for_session(
                entries,
                builtins,
                false,
                Some(default),
            )
        } else {
            grapt_extensions::mcp::tool_definitions(entries, builtins)
        };
        self.servers(entries)
            .into_iter()
            .map(|server| {
                let name = server["name"]
                    .as_str()
                    .ok_or(McpSnapshotError::UnreadableInspectionServerName)?;
                let tools = inspection_tools(name, &published);
                Ok(json!({"server":server,"tools":tools}))
            })
            .collect()
    }
}

fn inspection_tools(server: &str, published: &grapt_extensions::mcp::PublishedTools) -> Vec<Value> {
    let mut tools: Vec<Value> = published
        .routes
        .iter()
        .filter(|(_, route)| route.server == server)
        .map(|(name, _)| json!({"name":name}))
        .collect();
    tools.extend(
        omissions(server, published)
            .into_iter()
            .map(|row| json!({"name":row["tool"],"omission":row["reason"]})),
    );
    tools
}

/// The tools this server published that a model was NOT offered, each with the
/// reason it was withheld.
///
/// Matched on the RECORDED originating server, never on the qualified name's
/// prefix. `a_b_tool` starts with `a_` as well as `a_b_`, so prefix matching
/// would tell a server named `a` about a tool that was never its own.
fn omissions(server: &str, published: &grapt_extensions::mcp::PublishedTools) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut collect = |withheld: &[grapt_extensions::mcp::WithheldTool], reason: &str| {
        for tool in withheld {
            if tool.server == server {
                rows.push(json!({"tool": tool.name, "reason": reason}));
            }
        }
    };
    collect(
        &published.shadowed,
        "a built-in tool already answers to this name",
    );
    collect(
        &published.ambiguous,
        "another configured server publishes the same name, so neither is offered",
    );
    collect(
        &published.unpublished,
        "the combined tool catalog reached its bound",
    );
    rows
}

#[cfg(test)]
#[path = "connections/tests.rs"]
mod tests;
