//! Source settings are read locally; only the existing product owns config writes.
//! Only the user's own settings are a source: imported hooks run in every project.
use super::{files, home, is_home, literal, repository_rows, ImportCommand};
use crate::migration::{ImportError, MigrationError};
use crate::{ApiClient, CliLimits, ServiceDiscovery};
use grapt_api::wire::HookImportRequestDto;
use serde_json::{Map, Value};

pub(super) async fn run(
    command: ImportCommand,
    limits: CliLimits,
) -> Result<Vec<String>, ImportError> {
    let source = command.clone();
    let Source {
        hooks,
        directory,
        unread,
    } = tokio::task::spawn_blocking(move || read(&source))
        .await
        .map_err(ImportError::HookReader)?
        .map_err(ImportError::Files)?;
    if hooks.is_empty() {
        let mut rows = vec!["No enabled Claude command hooks found in user settings.".into()];
        rows.extend(unread);
        return Ok(rows);
    }
    let root = command
        .service_root
        .or_else(|| crate::command::terminal::user_profile(|name| std::env::var_os(name)))
        .ok_or(ImportError::HooksService)?;
    let discovered = ServiceDiscovery::try_new(root, env!("CARGO_PKG_VERSION"))?
        .discover()
        .await?;
    let client = ApiClient::from_discovered(&discovered, limits).map_err(ImportError::Client)?;
    let encoded =
        serde_json::to_string(&in_workspace(hooks.clone())).map_err(ImportError::HooksEncode)?;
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
    rows.push(
        "Imported hooks run in every project, from the workspace of the session that fires them."
            .into(),
    );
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
        rows.extend(
            hooks
                .get(event.as_str())
                .map(command_rows)
                .unwrap_or_default(),
        );
    }
    for event in result.skipped.as_slice() {
        rows.push(format!("kept existing {}", event.as_str()));
    }
    rows.extend(unread);
    Ok(rows)
}

/// Every command an event gains, as the source wrote it.
fn command_rows(groups: &Value) -> Vec<String> {
    let mut rows = Vec::new();
    for group in groups.as_array().into_iter().flatten() {
        let Some(hooks) = group.get("hooks").and_then(Value::as_array) else {
            rows.push(format!("  binds {}", literal(group)));
            continue;
        };
        let matcher = group
            .get("matcher")
            .map(|matcher| format!(" on {}", literal(matcher)))
            .unwrap_or_default();
        for hook in hooks {
            let command = literal(hook.get("command").unwrap_or(hook));
            rows.push(format!("  runs {command}{matcher}"));
        }
    }
    rows
}

struct Source {
    hooks: Map<String, Value>,
    directory: String,
    /// Report rows for repository settings that were left alone.
    unread: Vec<String>,
}

fn read(command: &ImportCommand) -> Result<Source, MigrationError> {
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
    let home = home()?;
    let user = home.join(".claude/settings.json");
    // Run from the home directory, the first of these is the user's own file.
    let own = usize::from(is_home(&directory, &home));
    let repository = [".claude/settings.json", ".claude/settings.local.json"]
        .into_iter()
        .skip(own)
        .map(|name| directory.join(name));
    let unread = repository_rows(repository, "repository hooks never become user hooks");
    let hooks = match files::read(&user)? {
        Some(bytes) => user_hooks(&bytes)?,
        None => Map::new(),
    };
    Ok(Source {
        hooks,
        directory: directory.to_string_lossy().into_owned(),
        unread,
    })
}

fn user_hooks(bytes: &[u8]) -> Result<Map<String, Value>, MigrationError> {
    let settings: Value =
        serde_json::from_slice(bytes).map_err(MigrationError::ClaudeSettingsContainInvalidJson)?;
    let object = settings
        .as_object()
        .ok_or(MigrationError::Claude("settings must be a JSON object"))?;
    let disabled = match object.get("disableAllHooks") {
        Some(value) => value
            .as_bool()
            .ok_or(MigrationError::DisableAllHooksNotBoolean)?,
        None => false,
    };
    let Some(hooks) = object.get("hooks").filter(|_| !disabled) else {
        return Ok(Map::new());
    };
    let hooks = hooks
        .as_object()
        .ok_or(MigrationError::HooksNotEventObject)?;
    if hooks.len() > 32 {
        return Err(MigrationError::SourceExceedsHookEvents);
    }
    if hooks.values().any(|groups| !groups.is_array()) {
        return Err(MigrationError::Hook("event must contain groups"));
    }
    Ok(hooks.clone())
}

/// Start each command in the workspace that fires it. The path is resolved
/// when the hook runs: naming the importing directory here would run that
/// repository's files from every other project. Failing to get there exits 1,
/// a plain failure: exit 2 would read as the hook refusing the tool call, and
/// is what a POSIX shell gives for an unset `${NAME:?}`.
fn in_workspace(mut hooks: Map<String, Value>) -> Map<String, Value> {
    let enter = if cfg!(windows) {
        "if (-not $env:CLAUDE_PROJECT_DIR) { exit 1 }; try { Set-Location -LiteralPath $env:CLAUDE_PROJECT_DIR -ErrorAction Stop } catch { exit 1 }"
    } else {
        "[ -n \"$CLAUDE_PROJECT_DIR\" ] && cd -- \"$CLAUDE_PROJECT_DIR\" || exit 1"
    };
    let commands = hooks
        .values_mut()
        .filter_map(Value::as_array_mut)
        .flatten()
        .filter_map(|group| group.get_mut("hooks").and_then(Value::as_array_mut))
        .flatten()
        .filter_map(|hook| hook.get_mut("command"));
    for command in commands {
        if let Some(text) = command.as_str() {
            *command = Value::String(format!("{enter}\n{text}\n"));
        }
    }
    hooks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_imported_command_runs_only_in_its_workspace_and_never_exits_2(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let scratch = crate::testfs::ScratchDir::new("import-hook-workspace")?;
        let hooks = serde_json::from_value(
            serde_json::json!({"Stop": [{"hooks": [{"command": "echo ran > marker"}]}]}),
        )?;
        let hooks = in_workspace(hooks);
        let command = hooks["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .ok_or("command")?;
        let workspace = scratch.to_path_buf();
        let missing = workspace.join("missing");
        for (project, code) in [(None, 1), (Some(&missing), 1), (Some(&workspace), 0)] {
            let mut shell = if cfg!(windows) {
                let mut shell = std::process::Command::new("powershell.exe");
                shell.args(["-NoProfile", "-NonInteractive", "-Command"]);
                shell
            } else {
                let mut shell = std::process::Command::new("/bin/sh");
                shell.arg("-c");
                shell
            };
            let elsewhere = crate::testfs::ScratchDir::new("import-hook-elsewhere")?;
            shell
                .arg(command)
                .current_dir(&*elsewhere)
                .env_remove("CLAUDE_PROJECT_DIR")
                .envs(project.map(|path| ("CLAUDE_PROJECT_DIR", path)));
            assert_eq!(shell.output()?.status.code(), Some(code), "{project:?}");
            assert!(!elsewhere.join("marker").exists(), "{project:?}");
        }
        assert!(workspace.join("marker").exists());
        Ok(())
    }
}
