//! Per-child plugin paths and shell construction; no ambient environment writes.
use crate::claude_plugin::hooks::Context;
#[cfg(windows)]
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub(super) enum PluginShellError {
    #[cfg(windows)]
    #[error("SystemRoot is unavailable for plugin hooks")]
    SystemRootMissing,
    #[cfg(windows)]
    #[error("plugin hook shell is unavailable")]
    ShellUnavailable,
    #[error("plugin hook uses an unsupported runtime variable")]
    UnsupportedVariable,
    #[error("plugin hook path placeholders in single-quoted literals are not supported yet; use double quotes")]
    SingleQuotedPlaceholder,
}

pub(super) fn shell(text: &str, context: &Context) -> Result<Vec<String>, PluginShellError> {
    let (program, powershell) = program()?;
    validate(text, powershell)?;
    let text = if powershell {
        let bindings = context
            .environment()
            .iter()
            .map(|(name, _)| format!("${name}=$env:{name}; "))
            .collect::<String>();
        format!("{bindings}{text}")
    } else {
        text.to_owned()
    };
    Ok(if powershell {
        vec![
            program,
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            text,
        ]
    } else {
        vec![program, "-c".into(), text]
    })
}

fn program() -> Result<(String, bool), PluginShellError> {
    #[cfg(windows)]
    {
        for name in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(name) {
                let path = PathBuf::from(root).join("Git/bin/bash.exe");
                if path.is_absolute() && path.is_file() {
                    return Ok((path.to_string_lossy().into_owned(), false));
                }
            }
        }
        let system = std::env::var_os("SystemRoot").ok_or(PluginShellError::SystemRootMissing)?;
        let path = PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        if !path.is_absolute() || !path.is_file() {
            return Err(PluginShellError::ShellUnavailable);
        }
        Ok((path.to_string_lossy().into_owned(), true))
    }
    #[cfg(not(windows))]
    {
        Ok(("/bin/sh".into(), false))
    }
}

// Leave paths in child environment variables so shell expansion cannot turn a
// directory containing dollars, quotes or backticks into executable source.
fn validate(text: &str, powershell: bool) -> Result<(), PluginShellError> {
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let end = after.find('}');
        let key = end.map_or(after, |end| &after[..end]);
        if (key.starts_with("CLAUDE_") || key.starts_with("user_config."))
            && (end.is_none()
                || ![
                    "CLAUDE_PLUGIN_ROOT",
                    "CLAUDE_PLUGIN_DATA",
                    "CLAUDE_PROJECT_DIR",
                ]
                .contains(&key))
        {
            return Err(PluginShellError::UnsupportedVariable);
        }
        let Some(end) = end else {
            break;
        };
        rest = &after[end + 1..];
    }
    // Only an actual single-quoted literal prevents variable expansion. An
    // apostrophe inside a double-quoted command is ordinary text.
    let mut quote = None;
    let mut escaped = false;
    for (offset, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quote != Some('\'') && ((!powershell && ch == '\\') || (powershell && ch == '`')) {
            escaped = true;
        } else if (ch == '\'' && quote != Some('"')) || (ch == '"' && quote != Some('\'')) {
            quote = if quote.is_none() { Some(ch) } else { None };
        } else if ch == '$'
            && quote == Some('\'')
            && [
                "${CLAUDE_PLUGIN_ROOT}",
                "${CLAUDE_PLUGIN_DATA}",
                "${CLAUDE_PROJECT_DIR}",
            ]
            .iter()
            .any(|key| text[offset..].starts_with(key))
        {
            return Err(PluginShellError::SingleQuotedPlaceholder);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{shell, Context};

    #[test]
    fn plugin_paths_reach_only_the_child_without_shell_reinterpretation() -> Result<(), String> {
        let directory = std::env::temp_dir();
        let context = Context {
            root: directory.join("root $dollar 'quoted' `literal`"),
            data: directory.join("data $dollar"),
            project: directory.join("project $dollar"),
        };
        let argv = shell(
            "printf '%s\\n' \"Plugin's root: ${CLAUDE_PLUGIN_ROOT}\" \"${CLAUDE_PLUGIN_DATA}\" \"${CLAUDE_PROJECT_DIR}\"",
            &context,
        )
        .map_err(|error| error.to_string())?;
        assert!(shell("echo '${CLAUDE_PLUGIN_ROOT}'", &context).is_err());
        assert!(shell("echo \"${CLAUDE_UNKNOWN}\"", &context).is_err());
        assert!(std::env::var_os("CLAUDE_PLUGIN_ROOT").is_none());
        let output = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&directory)
            .envs(context.environment())
            .output()
            .map_err(|error| error.to_string())?;
        assert!(
            output.status.success(),
            "plugin shell failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).map_err(|error| error.to_string())?;
        let expected = context
            .environment()
            .into_iter()
            .enumerate()
            .map(|(index, (_, value))| {
                if index == 0 {
                    format!("Plugin's root: {value}")
                } else {
                    value
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(stdout.trim_end_matches(['\r', '\n']), expected);
        assert!(std::env::var_os("CLAUDE_PLUGIN_ROOT").is_none());
        Ok(())
    }
}
