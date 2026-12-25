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
        _ if requested.is_none() && !login => (
            crate::tools::shell_environment::shell_arguments(command)
                .into_iter()
                .map(str::to_owned)
                .collect(),
            cfg!(windows),
        ),
        "sh" | "bash" | "zsh" | "dash" => (
            vec![if login { "-lc" } else { "-c" }.into(), command.into()],
            false,
        ),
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
    #[cfg(windows)]
    if crate::tools::sandbox::msys::shell_cuts_off(&path, &arguments) {
        return Err(CommandError::CutOff);
    }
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
    #[cfg(windows)]
    #[error("{}", crate::tools::sandbox::msys::CUT_OFF)]
    CutOff,
    #[error("{0}")]
    Default(#[source] crate::tools::shell_environment::ShellProgramError),
    #[error("{0}")]
    Resolve(#[from] super::shell_path::ShellPathError),
}
