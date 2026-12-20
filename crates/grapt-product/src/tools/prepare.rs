//! Effect preparation dispatch and route capability binding for built-in, plugin, and MCP tools.

use std::path::Path;

use grapt_runtime::BoundedToolInput;
use grapt_types::{
    CapabilityId, EffectClass, EgressAuthority, FilesystemAuthority, PathIdentity, ProgramIdentity,
    RealizedEnforcement, ResolvedCapability,
};

use super::{
    agent_followup, agent_interrupt, agent_message, agent_spawn, agent_wait, agents, ask, coding,
    contained, decode_tool_input, delegation, diagnostics, documents, effects,
    filesystem_capability, history, image, memory, path_text, plan, protected_paths, read_history,
    sandbox_access, shell_environment, skill, terminal, web, EditArguments, EffectTarget,
    PreparationError, PreparedEffect, APPLY_PATCH_TOOL, BUILTIN_TOOL_NAMES, EDIT_TOOL,
    EXEC_COMMAND, GLOB_TOOL, GREP_TOOL, HISTORY_TOOL, INTEGRATION_COMMAND_TOOL, LIST_TOOL,
    PATCH_TOOL, PLAN_TOOL, READ_LINES_TOOL, READ_TOOL, SANDBOX_ACCESS_TOOL, SHELL_TOOL,
    SUBAGENT_TOOL, WRITE_STDIN, WRITE_TOOL,
};

#[cfg(test)]
pub(super) fn prepare_effect(
    root: &Path,
    tool: &str,
    input: &BoundedToolInput,
    routes: &std::collections::BTreeMap<String, grapt_extensions::mcp::McpRoute>,
) -> Result<PreparedEffect, String> {
    let published = grapt_extensions::mcp::PublishedTools {
        routes: routes.clone(),
        ..grapt_extensions::mcp::PublishedTools::default()
    };
    prepare_effect_inner(root, tool, input, &published, None, None, &[])
        .map_err(|error| error.to_string())
}

pub(super) fn prepare_effect_with_plugins(
    root: &Path,
    tool: &str,
    input: &BoundedToolInput,
    published: &grapt_extensions::mcp::PublishedTools,
    plugins: &crate::plugin_runtime::PluginRuntime,
    plugin_generation: Option<&grapt_plugin::PluginGeneration>,
    credential_environment: &[String],
) -> Result<PreparedEffect, PreparationError> {
    prepare_effect_inner(
        root,
        tool,
        input,
        published,
        Some(plugins),
        plugin_generation,
        credential_environment,
    )
}

fn prepare_edit(root: &Path, input: &BoundedToolInput) -> Result<PreparedEffect, PreparationError> {
    let args: EditArguments = decode_tool_input(input).map_err(PreparationError::native)?;
    let target = super::paths::resolve_existing_allowing_external(root, &args.path, true)
        .map_err(PreparationError::native)?;
    let resource = path_text(&target);
    Ok(PreparedEffect {
        capability: filesystem_capability(EffectClass::FilesystemWrite, &resource, true),
        target: EffectTarget::Edit(target),
        action: "fs.modify".to_owned(),
        resource,
    })
}

pub(super) fn prepare_effect_inner(
    root: &Path,
    tool: &str,
    input: &BoundedToolInput,
    published: &grapt_extensions::mcp::PublishedTools,
    plugins: Option<&crate::plugin_runtime::PluginRuntime>,
    plugin_generation: Option<&grapt_plugin::PluginGeneration>,
    credential_environment: &[String],
) -> Result<PreparedEffect, PreparationError> {
    // The internal integration-command effect is resolved before any route so
    // no published plugin or MCP tool can answer for it.
    if tool == INTEGRATION_COMMAND_TOOL {
        return effects::prepare_integration_command(root, input).map_err(PreparationError::native);
    }
    // BUILT-INS FIRST. Publication already refuses a qualified name that
    // shadows a built-in, but that guard lives in a different module and a
    // dispatch that consulted routes first would let a route which reached
    // this map by any other path answer for `read`. The built-in owns its
    // name here too, so both sides have to fail before a server can capture
    // one.
    if !BUILTIN_TOOL_NAMES.contains(&tool) {
        // An MCP name is resolved through the ROUTE recorded when it was
        // published, never by taking the qualified string apart: the join
        // character is also the sanitiser, so the name cannot say which half
        // was the server. A name with no route is a name this execution did
        // not publish, and it is refused rather than guessed at.
        if let (Some(plugins), Some(generation)) = (plugins, plugin_generation) {
            if let Some(route) =
                crate::plugin_runtime::PluginRuntime::route(generation, published, tool)
            {
                return prepare_plugin_effect(root, tool, route, input, plugins)
                    .map_err(PreparationError::native);
            }
        }
        if let Some(route) = published.routes.get(tool) {
            return prepare_mcp_effect(root, tool, route, input).map_err(PreparationError::native);
        }
    }
    let service = plugins.map_or(root, crate::plugin_runtime::PluginRuntime::service_root);
    match tool {
        web::FETCH_TOOL => web::prepare(root, input).map_err(PreparationError::native),
        agents::LIST_AGENTS_TOOL => {
            agents::prepare_list(root, input).map_err(PreparationError::native)
        }
        agent_wait::WAIT_AGENT_TOOL => {
            agent_wait::prepare(root, input).map_err(PreparationError::native)
        }
        agent_message::SEND_MESSAGE_TOOL => {
            agent_message::prepare(root, input).map_err(PreparationError::native)
        }
        agent_followup::FOLLOWUP_TASK_TOOL => {
            agent_followup::prepare(root, input).map_err(PreparationError::native)
        }
        WRITE_TOOL | GLOB_TOOL | GREP_TOOL | READ_LINES_TOOL | LIST_TOOL | PATCH_TOOL
        | APPLY_PATCH_TOOL => coding::prepare(root, tool, input).map_err(PreparationError::native),
        READ_TOOL => documents::prepare_read(root, input),
        image::TOOL => image::prepare(root, input).map_err(PreparationError::native),
        documents::READ_PDF_TOOL
        | documents::READ_NOTEBOOK_TOOL
        | documents::EDIT_NOTEBOOK_TOOL => {
            documents::prepare(root, tool, input).map_err(PreparationError::native)
        }
        diagnostics::navigation::TOOL => {
            diagnostics::navigation::prepare(root, service, credential_environment, input)
                .map_err(PreparationError::native)
        }
        EDIT_TOOL => prepare_edit(root, input),
        SUBAGENT_TOOL => {
            delegation::prepare_subagent(root, input).map_err(PreparationError::native)
        }
        agent_interrupt::INTERRUPT_AGENT_TOOL => {
            agent_interrupt::prepare(root, input).map_err(PreparationError::native)
        }
        agent_spawn::SPAWN_AGENT_TOOL => {
            agent_spawn::prepare(root, input).map_err(PreparationError::native)
        }
        skill::SKILL_TOOL => skill::prepare(root, input).map_err(PreparationError::native),
        PLAN_TOOL => plan::prepare(root, input).map_err(PreparationError::native),
        ask::TOOL => ask::prepare(root, input).map_err(PreparationError::native),
        HISTORY_TOOL => history::prepare(root, input).map_err(PreparationError::native),
        read_history::TOOL => read_history::prepare(root, input).map_err(PreparationError::native),
        memory::TOOL => memory::prepare(root, input, false),
        SANDBOX_ACCESS_TOOL => sandbox_access::prepare(
            root,
            input,
            shell_environment::Environment::read(service, root, credential_environment)
                .map_err(PreparationError::native)?,
        ),
        EXEC_COMMAND => terminal::prepare_exec(
            root,
            input,
            shell_environment::Environment::read(service, root, credential_environment)
                .map_err(PreparationError::native)?,
        )
        .map_err(PreparationError::native),
        WRITE_STDIN => Err(PreparationError::StdinRequiresRegistry),
        SHELL_TOOL => contained::prepare_shell(root, service, input, credential_environment)
            .map_err(PreparationError::native),
        _ => Err(PreparationError::UnknownTool),
    }
}

#[derive(Debug, thiserror::Error)]
enum PluginPrepareError {
    #[error("plugin tool arguments are not JSON: {0}")]
    InvalidJson(#[source] serde_json::Error),
    #[error("plugin runtime identity is absent")]
    MissingRuntimeIdentity,
}

#[derive(Debug, thiserror::Error)]
enum McpPrepareError {
    #[error("MCP tool arguments are not JSON: {0}")]
    InvalidJson(#[source] serde_json::Error),
    #[error("MCP tool arguments must be a JSON object")]
    NonObjectArguments,
    #[error("MCP server {server:?} has no resolved program to bind an approval to")]
    MissingProgram { server: String },
}

fn prepare_plugin_effect(
    root: &Path,
    tool: &str,
    route: grapt_plugin::PluginToolRoute,
    input: &BoundedToolInput,
    plugins: &crate::plugin_runtime::PluginRuntime,
) -> Result<PreparedEffect, PluginPrepareError> {
    let arguments: serde_json::Value =
        serde_json::from_slice(input.as_bytes()).map_err(PluginPrepareError::InvalidJson)?;
    let runtime = plugins
        .runtime_identity()
        .ok_or(PluginPrepareError::MissingRuntimeIdentity)?;
    let canonical = grapt_store::event::canonical::canonical_string(&arguments);
    let program = ProgramIdentity::new(
        PathIdentity::canonical(path_text(&runtime.executable)),
        vec![
            route.plugin_id.clone(),
            route.generation.value().to_string(),
            route.callback.to_string(),
            tool.to_owned(),
            canonical,
        ],
        PathIdentity::canonical(path_text(root)),
        Vec::new(),
    );
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        Some(program),
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::Plugin { route, arguments },
        action: tool.to_owned(),
        resource: tool.to_owned(),
    })
}

/// Bind an MCP call to a capability the user can meaningfully approve.
///
/// Ratified law C5: approval binds the exact PROGRAM and ARGUMENT VECTOR, and
/// a later argv rewrite is a different capability rather than the approved
/// one. An MCP server is a spawned program, so that law applies literally
/// here: the capability carries the declared command, the tool the server
/// published, and the arguments as canonical JSON.
///
/// The consequence is the one that matters. Approving `github_create_issue`
/// with one set of arguments does not approve it with another, and a
/// declaration repointed at a different command is a different capability
/// rather than a reused approval — so an approval cannot be inherited by a
/// server the user never agreed to run.
fn prepare_mcp_effect(
    root: &Path,
    qualified: &str,
    route: &grapt_extensions::mcp::McpRoute,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, McpPrepareError> {
    let arguments: serde_json::Value =
        serde_json::from_slice(input.as_bytes()).map_err(McpPrepareError::InvalidJson)?;
    if !arguments.is_object() {
        return Err(McpPrepareError::NonObjectArguments);
    }
    // Canonical rather than as-received, so two spellings of one argument set
    // are one capability and cannot be used to dodge a prior refusal.
    let canonical = grapt_store::event::canonical::canonical_string(&arguments);

    // A connection with no recorded program cannot be bound to one, and an
    // approval that binds nothing is not an approval.
    if route.launch.program.is_empty() {
        return Err(McpPrepareError::MissingProgram {
            server: route.server.clone(),
        });
    }
    let mut argv = route.launch.arguments.clone();
    argv.push(route.tool.as_str().to_owned());
    argv.push(canonical);
    // Bind the capability to this published route. The registry separately
    // permits transport recovery under its immutable declaration grant;
    // a newly published route still has its own capability identity.
    argv.push(format!("connection:{}", route.launch.incarnation));

    // The RESOLVED program and the cwd the child ACTUALLY ran in, not the
    // configured string and not the Session root. `spawn_local` resolves a
    // bare program itself, and binding what was declared rather than what ran
    // would be a capability describing something that never executed.
    let identity = ProgramIdentity::new(
        PathIdentity::canonical(route.launch.program.clone()),
        argv,
        PathIdentity::canonical(route.launch.cwd.clone()),
        Vec::new(),
    );
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        Some(identity),
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::Mcp {
            route: route.clone(),
            arguments,
        },
        // The action a user sees is the qualified name, which is also what the
        // model was shown and what a receipt records. One identity, three
        // places, per the oracle's own posture at tool/mcp.ts:114.
        action: qualified.to_owned(),
        resource: format!("{}/{}", route.server, route.tool.as_str()),
    })
}
