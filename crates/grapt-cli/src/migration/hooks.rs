//! Source settings are read locally; only the existing product owns config writes.
use super::{files, home, ImportCommand, Path};
use crate::migration::{ImportError, MigrationError};
use crate::{ApiClient, CliLimits, ServiceDiscovery};
use grapt_api::wire::HookImportRequestDto;
use serde_json::{Map, Value};

pub(super) async fn run(
    command: ImportCommand,
    limits: CliLimits,
) -> Result<Vec<String>, ImportError> {
    let source = command.clone();
    let (hooks, directory) = tokio::task::spawn_blocking(move || read(&source))
        .await
        .map_err(ImportError::HookReader)?
        .map_err(ImportError::Files)?;
    if hooks.is_empty() {
        return Ok(vec!["No enabled Claude command hooks found.".into()]);
    }
    let root = command
        .service_root
        .or_else(|| crate::command::terminal::user_profile(|name| std::env::var_os(name)))
        .ok_or(ImportError::HooksService)?;
    let discovered = ServiceDiscovery::try_new(root, env!("CARGO_PKG_VERSION"))?
        .discover()
        .await?;
    let client = ApiClient::from_discovered(&discovered, limits).map_err(ImportError::Client)?;
    let encoded = serde_json::to_string(&hooks).map_err(ImportError::HooksEncode)?;
    let request = HookImportRequestDto {
        hooks: grapt_api::wire::BoundedString::try_new(encoded)
            .map_err(|_| ImportError::HooksBound)?,
        apply: command.apply,
    };
    let result = client
        .import_hooks(&directory, &request)
        .await
        .map_err(ImportError::HooksRequest)?;
    let mut rows = vec![format!(
        "import hooks from claude ({})",
        if command.apply {
            "apply"
        } else {
            "dry run; no hooks enabled"
        }
    )];
    rows.push(format!(
        "Hooks run future events in {}; command contents are not displayed.",
        directory.escape_debug()
    ));
    for event in result.imported.as_slice() {
        rows.push(format!(
            "{} {}",
            if command.apply {
                "imported"
            } else {
                "would import"
            },
            event.as_str()
        ));
    }
    for event in result.skipped.as_slice() {
        rows.push(format!("kept existing {}", event.as_str()));
    }
    Ok(rows)
}

fn read(command: &ImportCommand) -> Result<(Map<String, Value>, String), MigrationError> {
    let directory = command
        .directory
        .as_ref()
        .map(std::path::PathBuf::from)
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)
        .map_err(MigrationError::io("import working directory unavailable"))?;
    let directory = std::fs::canonicalize(directory).map_err(MigrationError::io(
        "hook working directory cannot be resolved",
    ))?;
    let mut merged = Map::new();
    let mut disabled = false;
    for path in [
        home()?.join(".claude/settings.json"),
        directory.join(".claude/settings.json"),
        directory.join(".claude/settings.local.json"),
    ] {
        let Some(bytes) = files::read(&path)? else {
            continue;
        };
        let settings: Value = serde_json::from_slice(&bytes)
            .map_err(MigrationError::ClaudeSettingsContainInvalidJson)?;
        let object = settings
            .as_object()
            .ok_or(MigrationError::Claude("settings must be a JSON object"))?;
        if let Some(value) = object.get("disableAllHooks") {
            disabled = value
                .as_bool()
                .ok_or(MigrationError::DisableAllHooksNotBoolean)?;
        }
        let Some(hooks) = object.get("hooks") else {
            continue;
        };
        for (event, groups) in hooks
            .as_object()
            .ok_or(MigrationError::HooksNotEventObject)?
        {
            let groups = groups
                .as_array()
                .ok_or(MigrationError::Hook("event must contain groups"))?;
            let previous = merged
                .entry(event.clone())
                .or_insert_with(|| Value::Array(Vec::new()));
            let previous = previous
                .as_array_mut()
                .ok_or(MigrationError::Hook("event group is malformed"))?;
            previous.extend(groups.iter().cloned());
            if merged.len() > 32 {
                return Err(MigrationError::SourceExceedsHookEvents);
            }
        }
    }
    if disabled {
        merged.clear();
    }
    for groups in merged.values_mut() {
        for group in groups
            .as_array_mut()
            .ok_or(MigrationError::Hook("groups must be an array"))?
        {
            if let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                for hook in hooks {
                    if let Some(text) = hook.get_mut("command") {
                        if let Some(command) = text.as_str() {
                            *text = Value::String(in_workspace(command, &directory));
                        }
                    }
                }
            }
        }
    }
    Ok((merged, directory.to_string_lossy().into_owned()))
}

fn in_workspace(command: &str, directory: &Path) -> String {
    let path = directory.to_string_lossy();
    #[cfg(windows)]
    {
        let path = path.replace('\'', "''");
        format!("$env:CLAUDE_PROJECT_DIR = '{path}'\nSet-Location -LiteralPath '{path}' -ErrorAction Stop\n{command}\n")
    }
    #[cfg(not(windows))]
    {
        let path = path.replace('\'', "'\\''");
        format!("export CLAUDE_PROJECT_DIR='{path}'\ncd '{path}' || exit\n{command}\n")
    }
}
