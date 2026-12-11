//! Connection catalogs reflect the capabilities actually composed by this
//! product. Declaring an MCP server does not establish a transport.

use serde_json::{json, Value};
use std::collections::BTreeMap;

use crate::dogfood::catalog_config::config_json;
#[cfg(test)]
use crate::dogfood::catalog_config::CatalogEnvironment;
use crate::dogfood::catalog_config::CatalogSources;
use crate::dogfood::mcp::McpTimeouts;
pub(crate) use grapt_mcp::host::declaration::runtime_declaration;

pub(crate) mod project_approval;

/// The document class a declared server came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigScope {
    User,
    Project,
}

fn scope_of(origin: grapt_plugin::PluginOrigin) -> ConfigScope {
    if crate::dogfood::catalog_config::user_owned(origin) {
        ConfigScope::User
    } else {
        ConfigScope::Project
    }
}

pub(crate) struct McpSnapshot {
    pub(crate) roots: crate::dogfood::mcp::roots::Config,
    pub(crate) declared: BTreeMap<String, crate::dogfood::mcp::Declaration>,
    /// Document scope per declared name, filled lockstep with `declared`.
    pub(crate) scope: BTreeMap<String, ConfigScope>,
    pub(crate) codemode_servers: std::collections::BTreeSet<String>,
    /// Project declarations without matching user approval. They cannot start
    /// a process or contact a remote service; each is reported to the Session.
    pub(crate) blocked: Vec<String>,
    pub(crate) project_servers: BTreeMap<String, project_approval::ProjectServer>,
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
    document: &crate::dogfood::catalog_config::CatalogDocument,
    index: usize,
    declarations: &mut RawDeclarations,
    global: &mut McpTimeouts,
) -> Result<(), String> {
    let Some(config) = document.value.get("mcp") else {
        return Ok(());
    };
    let config = config_json(config.value())?;
    let config = config
        .as_object()
        .ok_or_else(|| "MCP declarations must be an object".to_owned())?;
    let Some(servers) = server_map(config, global)? else {
        return Ok(());
    };
    for (name, value) in servers {
        if name.is_empty() || name.len() > 1024 {
            return Err("MCP server name is invalid".to_owned());
        }
        let fields = value
            .as_object()
            .ok_or_else(|| "MCP server declaration must be an object".to_owned())?;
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
        if declarations.len() > 256 {
            return Err("MCP catalog exceeds 256 servers".to_owned());
        }
    }
    Ok(())
}

/// The server map an `mcp` node declares, or `None` when the documented shape
/// carries no `servers`.
fn server_map<'c>(
    config: &'c serde_json::Map<String, Value>,
    global: &mut McpTimeouts,
) -> Result<Option<&'c serde_json::Map<String, Value>>, String> {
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
        return Err(
            "`servers` names a server declaration here, but at the top of `mcp` it is the documented map of servers. Move that declaration to `mcp.servers.servers`, or rename it."
                .to_owned(),
        );
    }
    let oracle_shape = servers_value.is_some() || config.contains_key("timeout");
    if oracle_shape {
        for key in config.keys() {
            if key != "servers" && key != "timeout" {
                return Err(format!(
                    "the MCP configuration declares `servers` or `timeout`, so it is read in the documented shape `mcp: {{ servers, timeout }}`; move `{key}` under `mcp.servers`"
                ));
            }
        }
        if let Some(fields) = config.get("timeout") {
            *global = McpTimeouts::layer(*global, fields, "the global MCP")
                .map_err(|error| error.to_string())?;
        }
    }
    let servers = if oracle_shape {
        match servers_value {
            Some(value) => value.as_object().ok_or_else(|| {
                "MCP `servers` must be an object of server declarations".to_owned()
            })?,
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
    declared: BTreeMap<String, crate::dogfood::mcp::Declaration>,
    scope: BTreeMap<String, ConfigScope>,
    codemode_servers: std::collections::BTreeSet<String>,
    blocked: Vec<String>,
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
    ) -> Result<(), String> {
        let flag = |key: &str| -> Result<Option<bool>, String> {
            fields
                .get(key)
                .map(|value| {
                    value
                        .as_bool()
                        .ok_or_else(|| format!("MCP {key} must be boolean"))
                })
                .transpose()
        };
        let disabled = flag("disabled")?.unwrap_or(false) || flag("enabled")? == Some(false);
        if disabled {
            self.scope.insert(name.clone(), scope_of(origin));
            self.declared
                .insert(name, crate::dogfood::mcp::Declaration::Disabled);
            return Ok(());
        }
        let declaration =
            grapt_mcp::host::declaration::configured_declaration(location, &name, fields, global)
                .map_err(|error| error.to_string())?;
        // Validated like any other, then not started when a project
        // declared it: a malformed one still refuses.
        if !matches!(declaration, crate::dogfood::mcp::Declaration::Disabled)
            && !crate::dogfood::catalog_config::user_owned(origin)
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
    pub(crate) fn read(sources: &CatalogSources, location: &str) -> Result<Self, String> {
        let roots = crate::dogfood::connection_mcp_port::read_roots(sources, location)
            .map_err(|error| error.to_string())?;
        // Each declaration keeps the document that made it, so a refusal names
        // that document: the one a user must edit, not merely the first one
        // that mentions MCP.
        let mut declarations = RawDeclarations::new();
        // Global phase budgets, later documents overriding earlier ones, exactly
        // as the oracle's `Object.assign` over its document list does.
        let mut global = McpTimeouts::default();
        for (index, document) in sources.documents.iter().enumerate() {
            read_document(document, index, &mut declarations, &mut global)
                .map_err(|reason| document.refusal(&reason))?;
        }
        let mut admitted = Admitted::default();
        let approvals = project_approval::Approvals::read(sources, location)?;
        let mut project_servers = BTreeMap::new();
        for (name, (mut fields, origin, index)) in declarations {
            let approved = if !crate::dogfood::catalog_config::user_owned(origin) {
                let mut preview = project_approval::preview(
                    location,
                    &sources.documents[index].source,
                    &name,
                    &fields,
                    global,
                )?;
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
                .admit(location, name, &fields, origin, approved, global)
                .map_err(|reason| sources.documents[index].refusal(&reason))?;
        }
        let Admitted {
            declared,
            scope,
            codemode_servers,
            blocked,
        } = admitted;
        Ok(Self {
            roots,
            declared,
            scope,
            codemode_servers,
            blocked,
            project_servers,
        })
    }

    pub(crate) async fn prepare_roots(
        &self,
        registry: &crate::dogfood::mcp::McpRegistry,
        key: &str,
        revision: crate::dogfood::mcp::roots::Revision,
    ) -> Result<(), crate::dogfood::mcp::roots::RootAuthorityError> {
        registry
            .configure_roots(key, &self.roots, &self.declared, revision)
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
                    "disabled": matches!(declaration, crate::dogfood::mcp::Declaration::Disabled),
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
        entries: &BTreeMap<String, crate::dogfood::mcp::ServerEntry>,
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
        entries: &BTreeMap<String, crate::dogfood::mcp::ServerEntry>,
    ) -> Result<Vec<Value>, String> {
        let published = crate::dogfood::mcp::tool_definitions(
            entries,
            crate::dogfood::tools::BUILTIN_TOOL_NAMES,
        );
        self.servers(entries)
            .into_iter()
            .map(|server| {
                let name = server["name"]
                    .as_str()
                    .ok_or("MCP inspection server name is unreadable")?;
                let tools = inspection_tools(name, &published);
                Ok(json!({"server":server,"tools":tools}))
            })
            .collect()
    }
}

fn inspection_tools(server: &str, published: &crate::dogfood::mcp::PublishedTools) -> Vec<Value> {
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
fn omissions(server: &str, published: &crate::dogfood::mcp::PublishedTools) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut collect = |withheld: &[crate::dogfood::mcp::WithheldTool], reason: &str| {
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
