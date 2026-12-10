//! Bounded lifecycle-hook declarations and additive, narrow-only project bindings.
//!
//! User-owned `hook_commands` declares the execution allowlist. `hooks` maps an
//! event to names in that allowlist. Every user binding is mandatory: project
//! bindings can add constraints but cannot replace, remove or retime user hooks.
//! Repeating a binding never repeats execution. Unknown names/events/fields fail
//! closed; command contents are never included in refusal messages.
//!
//! Trust filtering. Modified for Grapt's JSONC
//! catalog, strict bounds and additive enforcement (rather than state overrides).
//! Copyright 2025 OpenAI. Licensed under the Apache License, Version
//! 2.0 (https://www.apache.org/licenses/LICENSE-2.0); provided AS IS, without
//! warranties or conditions of any kind. See the repository's LICENSE-APACHE.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::matcher::Matcher;
use grapt_config::ConfigValue;

#[path = "inline.rs"]
mod inline;

use crate::dogfood::catalog_config::{
    user_owned, CatalogDocument, CatalogEnvironment, CatalogSources,
};

const MAX_HOOKS_PER_EVENT: usize = 16;
const MAX_COMMANDS: usize = MAX_HOOKS_PER_EVENT * Event::ALL.len();
const MAX_NAME_BYTES: usize = 128;
const MAX_COMMAND_BYTES: usize = 8192;
const MAX_ARGUMENTS: usize = 128;
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const MAX_TIMEOUT_MS: u64 = 60_000;

pub(in crate::dogfood) use grapt_session::notice::LifecycleEvent as Event;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum HookSettingsError {
    /// The catalog source reader still reports text.
    #[error("{0}")]
    Sources(String),
    #[error("{0}")]
    Plugins(#[from] crate::dogfood::claude_plugins::CatalogError),
    #[error("{refusal}")]
    Document {
        refusal: String,
        #[source]
        reason: HookRuleError,
    },
}

impl HookSettingsError {
    fn document(document: &CatalogDocument, reason: HookRuleError) -> Self {
        Self::Document {
            refusal: document.refusal(&reason.to_string()),
            reason,
        }
    }
}

/// Why one configuration document's hook declarations or bindings are refused.
#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum HookRuleError {
    #[error("hook configuration document must be an object")]
    DocumentNotObject,
    #[error("project config cannot declare hook_commands")]
    ProjectDeclaresCommands,
    #[error("hooks must be an event object")]
    HooksNotObject,
    #[error("{0}")]
    UnknownEvent(#[source] Box<grapt_session::notice::NoticeError>),
    #[error("hooks event must be an array of command names")]
    EventNotArray,
    #[error("hooks event exceeds 16 bindings")]
    EventBindingLimit,
    #[error("effective hooks event exceeds 16 commands")]
    EffectiveEventLimit,
    #[error("hook_commands must be a named-command object")]
    CommandsNotObject,
    #[error("hook_commands exceeds {} declarations", MAX_COMMANDS)]
    DeclarationLimit,
    #[error("hook_commands cannot redefine an existing command")]
    CommandRedefined,
    #[error("effective hook_commands exceeds {} declarations", MAX_COMMANDS)]
    EffectiveDeclarationLimit,
    #[error("hook command name must be 1..128 ASCII letters, digits, '.', '_' or '-'")]
    InvalidName,
    #[error("hook command declaration directory must be absolute")]
    RelativeDirectory,
    #[error("hook command must be an object")]
    CommandNotObject,
    #[error("hook command contains an unknown or repeated field")]
    CommandField,
    #[error("hook command.command must be an argv array")]
    ArgvNotArray,
    #[error("hook command argv must contain 1..128 arguments")]
    ArgvCountRange,
    #[error("hook command argv arguments must be strings")]
    ArgumentNotString,
    #[error("hook command argv byte count overflowed")]
    ArgvByteOverflow,
    #[error("hook command argv must be NUL-free and at most 8192 bytes")]
    ArgvNulOrOversize,
    #[error("hook command executable must be an absolute path")]
    RelativeExecutable,
    #[error("hook command timeout_ms must be an integer in 1..60000")]
    TimeoutMsRange,
    #[error("invalid hook identity")]
    InvalidIdentity,
    #[error("hook required must be true or false")]
    RequiredNotBool,
    #[error("hook async must be true or false")]
    AsyncNotBool,
    #[error("hook cannot combine async: true with required: true")]
    AsyncRequiredConflict,
    #[error("hook async: true is only permitted on non-gating observation or post events")]
    AsyncDisallowedEvent,
    #[error("plugin hooks require command objects")]
    PluginNamedBinding,
    #[error("hook matcher must be a string")]
    MatcherNotString,
    #[error("{0}")]
    Matcher(#[from] super::matcher::InvalidMatcher),
    #[error("hook group requires hooks[]")]
    GroupWithoutHooks,
    #[error("hook group exceeds 16 commands")]
    GroupLimit,
    #[error("hooks binding is not declared in user hook_commands")]
    Undeclared,
    #[error(
        "project config cannot declare inline hook commands; use a user hook_commands binding"
    )]
    ProjectInlineCommand,
    #[error("hook type must be command")]
    TypeNotCommand,
    #[error("inline hook command must be NUL-free and contain 1..8192 bytes")]
    InlineCommandText,
    #[error("hook timeout must be integer seconds in 1..60")]
    InlineTimeoutRange,
    #[error("inline hook identity encoding failed")]
    InlineIdentityEncode(#[source] serde_json::Error),
    #[error("invalid inline hook identity")]
    InvalidInlineIdentity,
    #[error("{0}")]
    PluginShell(#[from] super::plugin::PluginShellError),
    #[error("hook binding must be a command name or matcher/hooks object")]
    BindingNotObject,
    #[error("hook binding contains an unknown or repeated field")]
    BindingField,
    #[cfg(windows)]
    #[error("SystemRoot is unavailable for command hook")]
    SystemRootMissing,
    #[cfg(windows)]
    #[error("hook shell must be absolute")]
    RelativeShell,
}

/// An explicit argv, including a fixed shell for user-owned inline commands.
/// The executable must be absolute so a project cannot substitute it through
/// the working directory or PATH. The cwd
/// belongs to the declaration, not a project binding, so relative script
/// arguments keep their user-selected base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::dogfood) struct HookCommand {
    pub(in crate::dogfood) name: grapt_types::HookId,
    pub(in crate::dogfood) directory: PathBuf,
    pub(in crate::dogfood) command: Vec<String>,
    pub(in crate::dogfood) timeout_ms: u64,
    pub(super) matcher: Option<Matcher>,
    pub(super) permits_allow: bool,
    pub(super) plugin: Option<super::plugin::Context>,
    /// Set only by the user: a failure of this hook stops the turn instead of
    /// being skipped with a warning.
    pub(super) required: bool,
    /// When true, the hook runs asynchronously on a bounded background tracker
    /// without blocking the triggering tool call or turn.
    pub(in crate::dogfood) async_run: bool,
}

impl HookCommand {
    pub(super) fn matches(&self, tool: Option<&str>, alias: Option<&str>) -> bool {
        tool.is_none_or(|name| {
            self.matcher.as_ref().is_none_or(|matcher| {
                matcher.matches(name) || alias.is_some_and(|alias| matcher.matches(alias))
            })
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::dogfood) struct HookSettings {
    events: BTreeMap<Event, Vec<HookCommand>>,
}

impl HookSettings {
    /// Uses the same content-bound origin classification as permissions/plugins;
    /// a profile in a checkout does not become user authority by being selected.
    pub(in crate::dogfood) fn load(
        workspace: &Path,
        service_root: &Path,
    ) -> Result<Self, HookSettingsError> {
        let environment =
            CatalogEnvironment::read(service_root).map_err(HookSettingsError::Sources)?;
        let sources =
            CatalogSources::read(workspace, environment).map_err(HookSettingsError::Sources)?;
        Self::from_catalog(&sources)
    }

    pub(in crate::dogfood) fn commands(&self, event: Event) -> &[HookCommand] {
        self.events.get(&event).map_or(&[], Vec::as_slice)
    }

    /// Resolve declarations before bindings so trust never depends on whether a
    /// project document precedes an explicit user document in catalog order.
    /// User source order, then project source order, then array order determines
    /// execution order per event. No project binding can reorder user hooks.
    pub(in crate::dogfood) fn from_sources(
        documents: &[CatalogDocument],
    ) -> Result<Self, HookSettingsError> {
        Self::compose(documents, &[])
    }

    pub(in crate::dogfood) fn from_catalog(
        sources: &CatalogSources,
    ) -> Result<Self, HookSettingsError> {
        let plugins = crate::dogfood::claude_plugins::hooks::load(sources)?;
        Self::compose(&sources.documents, &plugins)
    }

    pub(in crate::dogfood) fn from_catalog_typed(
        sources: &CatalogSources,
    ) -> Result<Self, crate::dogfood::claude_plugins::CatalogError> {
        let plugins = crate::dogfood::claude_plugins::hooks::load(sources)?;
        Self::compose(&sources.documents, &plugins)
            .map_err(|error| crate::dogfood::claude_plugins::CatalogError::from(error.to_string()))
    }

    fn compose(
        documents: &[CatalogDocument],
        plugins: &[(CatalogDocument, super::plugin::Context)],
    ) -> Result<Self, HookSettingsError> {
        let mut declared = BTreeMap::new();
        for document in documents {
            let refused = |reason| HookSettingsError::document(document, reason);
            if document.value.as_object().is_none() {
                return Err(refused(HookRuleError::DocumentNotObject));
            }
            if let Some(value) = document.value.get("hook_commands") {
                if !user_owned(document.origin) {
                    return Err(refused(HookRuleError::ProjectDeclaresCommands));
                }
                declarations(value.value(), &document.directory, &mut declared).map_err(refused)?;
            }
        }

        let mut settings = Self::default();
        // User enforcement always runs first, regardless of source interleaving.
        // Projects may not even reorder it by repeating a user binding earlier.
        let ordered = documents
            .iter()
            .filter(|document| user_owned(document.origin))
            .map(|document| (document, None))
            .chain(
                plugins
                    .iter()
                    .map(|(document, context)| (document, Some(context))),
            )
            .chain(
                documents
                    .iter()
                    .filter(|document| !user_owned(document.origin))
                    .map(|document| (document, None)),
            );
        for (document, context) in ordered {
            if let Some(value) = document.value.get("hooks") {
                settings
                    .bind(value.value(), &declared, document, context)
                    .map_err(|reason| HookSettingsError::document(document, reason))?;
            }
        }
        Ok(settings)
    }

    fn bind(
        &mut self,
        value: &ConfigValue,
        declared: &BTreeMap<String, HookCommand>,
        document: &CatalogDocument,
        context: Option<&super::plugin::Context>,
    ) -> Result<(), HookRuleError> {
        let events = value.as_object().ok_or(HookRuleError::HooksNotObject)?;
        for (name, bindings) in events {
            let event = Event::parse(name.value().as_str())
                .map_err(|error| HookRuleError::UnknownEvent(Box::new(error)))?;
            let bindings = bindings
                .value()
                .as_array()
                .ok_or(HookRuleError::EventNotArray)?;
            if bindings.len() > MAX_HOOKS_PER_EVENT {
                return Err(HookRuleError::EventBindingLimit);
            }
            let commands = self.events.entry(event).or_default();
            for binding in bindings {
                for command in inline::binding(binding.value(), declared, document, event, context)?
                {
                    if command.async_run && !allows_async(event) {
                        return Err(HookRuleError::AsyncDisallowedEvent);
                    }
                    // A project repetition cannot rerun or weaken a user binding.
                    if commands.iter().any(|previous| {
                        previous.name == command.name && previous.matcher == command.matcher
                    }) {
                        continue;
                    }
                    if commands.len() >= MAX_HOOKS_PER_EVENT {
                        return Err(HookRuleError::EffectiveEventLimit);
                    }
                    commands.push(command);
                }
            }
        }
        Ok(())
    }
}

fn declarations(
    value: &ConfigValue,
    directory: &Path,
    declared: &mut BTreeMap<String, HookCommand>,
) -> Result<(), HookRuleError> {
    let entries = value.as_object().ok_or(HookRuleError::CommandsNotObject)?;
    if entries.len() > MAX_COMMANDS {
        return Err(HookRuleError::DeclarationLimit);
    }
    for (name, value) in entries {
        let name = name.value().as_str();
        valid_name(name)?;
        let command = parse_command(name, directory, value.value())?;
        if let Some(previous) = declared.get(name) {
            if previous != &command {
                return Err(HookRuleError::CommandRedefined);
            }
            continue;
        }
        if declared.len() >= MAX_COMMANDS {
            return Err(HookRuleError::EffectiveDeclarationLimit);
        }
        declared.insert(name.to_owned(), command);
    }
    Ok(())
}

fn valid_name(name: &str) -> Result<(), HookRuleError> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(HookRuleError::InvalidName);
    }
    Ok(())
}

fn parse_command(
    name: &str,
    directory: &Path,
    value: &ConfigValue,
) -> Result<HookCommand, HookRuleError> {
    if !directory.is_absolute() {
        return Err(HookRuleError::RelativeDirectory);
    }
    let object = value.as_object().ok_or(HookRuleError::CommandNotObject)?;
    let mut seen = BTreeSet::new();
    for (key, _) in object {
        let key = key.value().as_str();
        if !matches!(key, "command" | "timeout_ms" | "required" | "async") || !seen.insert(key) {
            return Err(HookRuleError::CommandField);
        }
    }
    let argv = value
        .get("command")
        .and_then(|value| value.value().as_array())
        .ok_or(HookRuleError::ArgvNotArray)?;
    if argv.is_empty() || argv.len() > MAX_ARGUMENTS {
        return Err(HookRuleError::ArgvCountRange);
    }
    let mut bytes = 0usize;
    let mut command = Vec::with_capacity(argv.len());
    for argument in argv {
        let argument = argument
            .value()
            .as_str()
            .ok_or(HookRuleError::ArgumentNotString)?;
        bytes = bytes
            .checked_add(argument.len())
            .and_then(|bytes| bytes.checked_add(1))
            .ok_or(HookRuleError::ArgvByteOverflow)?;
        if argument.contains('\0') || bytes > MAX_COMMAND_BYTES {
            return Err(HookRuleError::ArgvNulOrOversize);
        }
        command.push(argument.to_owned());
    }
    if !Path::new(&command[0]).is_absolute() {
        return Err(HookRuleError::RelativeExecutable);
    }
    let timeout_ms = match value.get("timeout_ms") {
        Some(value) => value
            .value()
            .as_number()
            .and_then(|number| number.as_u64())
            .filter(|timeout| (1..=MAX_TIMEOUT_MS).contains(timeout))
            .ok_or(HookRuleError::TimeoutMsRange)?,
        None => DEFAULT_TIMEOUT_MS,
    };
    let required = required(value)?;
    let async_run = async_flag(value)?;
    if async_run && required {
        return Err(HookRuleError::AsyncRequiredConflict);
    }
    Ok(HookCommand {
        name: grapt_types::HookId::new(name).ok_or(HookRuleError::InvalidIdentity)?,
        directory: directory.to_path_buf(),
        command,
        timeout_ms,
        matcher: None,
        permits_allow: false,
        plugin: None,
        required,
        async_run,
    })
}

/// `required` is an optional boolean; anything else is refused, not ignored.
pub(super) fn required(value: &ConfigValue) -> Result<bool, HookRuleError> {
    value.get("required").map_or(Ok(false), |value| {
        value
            .value()
            .as_bool()
            .ok_or(HookRuleError::RequiredNotBool)
    })
}

/// `async` is an optional boolean; anything else is refused, not ignored.
pub(super) fn async_flag(value: &ConfigValue) -> Result<bool, HookRuleError> {
    value.get("async").map_or(Ok(false), |value| {
        value.value().as_bool().ok_or(HookRuleError::AsyncNotBool)
    })
}

/// Only non-gating observation and post events that outlive turn dispatch permit
/// non-blocking `async: true` hooks. `SessionEnd` runs only during service close
/// right before background hooks are cancelled, so `async: true` is refused there.
pub(super) fn allows_async(event: Event) -> bool {
    match event {
        Event::PostToolUse
        | Event::PostCompact
        | Event::Notification
        | Event::Stop
        | Event::SubagentStop
        | Event::WaitingForInput => true,
        Event::SessionStart
        | Event::UserPromptSubmit
        | Event::PreToolUse
        | Event::PermissionRequest
        | Event::PreCompact
        | Event::SubagentStart
        | Event::SessionEnd => false,
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
