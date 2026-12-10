//! Configured command groups share the bounded, user-owned executor.
use super::*;

pub(super) fn binding(
    value: &ConfigValue,
    declared: &BTreeMap<String, HookCommand>,
    document: &CatalogDocument,
    event: Event,
    context: Option<&super::super::plugin::Context>,
) -> Result<Vec<HookCommand>, HookRuleError> {
    if let Some(name) = value.as_str() {
        if context.is_some() {
            return Err(HookRuleError::PluginNamedBinding);
        }
        return Ok(vec![named(name, declared, document, None)?]);
    }
    if !user_owned(document.origin) && value.get("async").is_some() {
        return Err(HookRuleError::ProjectAsyncDowngrade);
    }
    fields(value, &["matcher", "hooks"])?;
    let pattern = match value.get("matcher") {
        Some(value) => value
            .value()
            .as_str()
            .ok_or(HookRuleError::MatcherNotString)?,
        None => "",
    };
    let matcher = Some(Matcher::new(pattern)?);
    let hooks = value
        .get("hooks")
        .and_then(|value| value.value().as_array())
        .ok_or(HookRuleError::GroupWithoutHooks)?;
    if hooks.len() > MAX_HOOKS_PER_EVENT {
        return Err(HookRuleError::GroupLimit);
    }
    hooks
        .iter()
        .map(|hook| {
            if let Some(name) = hook.value().as_str() {
                if context.is_some() {
                    return Err(HookRuleError::PluginNamedBinding);
                }
                named(name, declared, document, matcher.clone())
            } else {
                command(hook.value(), document, event, matcher.clone(), context)
            }
        })
        .collect()
}

fn named(
    name: &str,
    declared: &BTreeMap<String, HookCommand>,
    document: &CatalogDocument,
    matcher: Option<Matcher>,
) -> Result<HookCommand, HookRuleError> {
    valid_name(name)?;
    let mut command = declared
        .get(name)
        .cloned()
        .ok_or(HookRuleError::Undeclared)?;
    command.permits_allow = user_owned(document.origin) && matcher.is_some();
    command.matcher = matcher;
    Ok(command)
}

fn command(
    value: &ConfigValue,
    document: &CatalogDocument,
    event: Event,
    matcher: Option<Matcher>,
    context: Option<&super::super::plugin::Context>,
) -> Result<HookCommand, HookRuleError> {
    if !user_owned(document.origin) {
        if value.get("async").is_some() && value.get("type").is_none() {
            return Err(HookRuleError::ProjectAsyncDowngrade);
        }
        return Err(HookRuleError::ProjectInlineCommand);
    }
    if !document.directory.is_absolute() {
        return Err(HookRuleError::RelativeDirectory);
    }
    // Only the user may make a hook's failure stop the turn; a plugin may not.
    match context {
        Some(_) => fields(value, &["type", "command", "timeout", "async"])?,
        None => fields(value, &["type", "command", "timeout", "required", "async"])?,
    }
    if value.get("type").and_then(|value| value.value().as_str()) != Some("command") {
        return Err(HookRuleError::TypeNotCommand);
    }
    let text = value
        .get("command")
        .and_then(|value| value.value().as_str())
        .filter(|text| {
            !text.trim().is_empty() && !text.contains('\0') && text.len() <= MAX_COMMAND_BYTES
        })
        .ok_or(HookRuleError::InlineCommandText)?;
    let timeout_ms = match value.get("timeout") {
        Some(value) => {
            value
                .value()
                .as_number()
                .and_then(|n| n.as_u64())
                .filter(|n| (1..=60).contains(n))
                .ok_or(HookRuleError::InlineTimeoutRange)?
                * 1000
        }
        None => DEFAULT_TIMEOUT_MS,
    };
    let required = super::required(value)?;
    let async_run = super::async_flag(value)?;
    if async_run && required {
        return Err(HookRuleError::AsyncRequiredConflict);
    }
    if async_run && !super::allows_async(event) {
        return Err(HookRuleError::AsyncDisallowedEvent);
    }
    let identity_value = if async_run {
        serde_json::json!([document.source, event.as_str(), text, timeout_ms, true])
    } else {
        serde_json::json!([document.source, event.as_str(), text, timeout_ms])
    };
    let identity =
        serde_json::to_vec(&identity_value).map_err(HookRuleError::InlineIdentityEncode)?;
    let digest: String = ring::digest::digest(&ring::digest::SHA256, &identity)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(HookCommand {
        name: grapt_types::HookId::new(format!("inline-{digest}"))
            .ok_or(HookRuleError::InvalidInlineIdentity)?,
        directory: document.directory.clone(),
        command: match context {
            Some(context) => super::super::plugin::shell(text, context)?,
            None => shell(text)?,
        },
        timeout_ms,
        matcher,
        permits_allow: true,
        plugin: context.cloned(),
        required,
        async_run,
    })
}

fn fields(value: &ConfigValue, allowed: &[&str]) -> Result<(), HookRuleError> {
    let object = value.as_object().ok_or(HookRuleError::BindingNotObject)?;
    let mut seen = BTreeSet::new();
    for (name, _) in object {
        if !allowed.contains(&name.value().as_str()) || !seen.insert(name.value().as_str()) {
            return Err(HookRuleError::BindingField);
        }
    }
    Ok(())
}

fn shell(text: &str) -> Result<Vec<String>, HookRuleError> {
    #[cfg(windows)]
    {
        let system = std::env::var_os("SystemRoot").ok_or(HookRuleError::SystemRootMissing)?;
        let program = PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        if !program.is_absolute() {
            return Err(HookRuleError::RelativeShell);
        }
        Ok(vec![
            program.to_string_lossy().into_owned(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            text.into(),
        ])
    }
    #[cfg(not(windows))]
    {
        Ok(vec!["/bin/sh".into(), "-c".into(), text.into()])
    }
}
