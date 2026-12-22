//! Shell invocation.
//! Modified by Grapt: prepared PATH discovery and explicit absolute paths.
use crate::tools::*;

pub(super) fn resolve(
    requested: Option<&str>,
    command: &str,
    login: bool,
    environment: &shell_environment::Environment,
) -> Result<(PathBuf, Vec<String>, bool), CommandError> {
    let (path, name) = match requested {
        Some(path) => {
            let path = PathBuf::from(path);
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(CommandError::NameNotUtf8)?
                .to_ascii_lowercase();
            (path, name)
        }
        None => (
            crate::tools::shell_environment::shell_program().map_err(CommandError::Default)?,
            if cfg!(windows) { "cmd" } else { "sh" }.into(),
        ),
    };
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let (arguments, cmd_shell) = match name {
        "sh" | "bash" | "zsh" | "dash" => {
            // A blank makes the launcher quote the script. Without quotes, an
            // MSYS shell expands its patterns and quotes before reading it.
            let blank = if cfg!(windows) { " " } else { "" };
            let mode = if login { "-lc" } else { "-c" };
            (vec![mode.into(), format!("{blank}{command}")], false)
        }
        "powershell" | "pwsh" => {
            let mut args = Vec::new();
            if !login {
                args.push("-NoProfile".into());
            }
            args.extend(["-Command".into(), command.into()]);
            (args, false)
        }
        "cmd" => (
            vec!["/D".into(), "/S".into(), "/C".into(), command.into()],
            true,
        ),
        _ => {
            return Err(CommandError::Unsupported {
                path,
                available: super::shell_path::available(environment),
            })
        }
    };
    let path =
        super::shell_path::resolve(path.to_str().ok_or(CommandError::PathNotUtf8)?, environment)?;
    Ok((path, arguments, cmd_shell))
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum CommandError {
    #[error("shell filename is not UTF-8")]
    NameNotUtf8,
    #[error("shell path is not UTF-8")]
    PathNotUtf8,
    #[error("shell {path:?} is unsupported; use sh, bash, zsh, dash, pwsh, powershell or cmd; available shells: {available}")]
    Unsupported { path: PathBuf, available: String },
    #[error("{0}")]
    Default(#[source] crate::tools::shell_environment::ShellProgramError),
    #[error("{0}")]
    Resolve(#[from] super::shell_path::ShellPathError),
}
