//! Bounded project memory inspection and cleanup grammar.

use std::path::PathBuf;

use grapt_types::memory::{validate_query, MemoryName};

use crate::command_error::CommandError;

const MAX_ARGS: usize = 16;
const MAX_ARG_BYTES: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryAction {
    List,
    Show(MemoryName),
    Search(String),
    ClearOne(MemoryName),
    ClearAll,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryCommand {
    pub action: MemoryAction,
    pub project: Option<PathBuf>,
    pub service: Option<PathBuf>,
    pub json: bool,
}

pub(super) fn parse(args: &[String]) -> Result<MemoryCommand, CommandError> {
    if args.len() > MAX_ARGS
        || args
            .iter()
            .any(|v| v.is_empty() || v.len() > MAX_ARG_BYTES || v.chars().any(char::is_control))
    {
        return Err(usage());
    }
    let mut project = None;
    let mut service = None;
    let mut json = false;
    let mut all = false;
    let mut positionals: Vec<&str> = Vec::new();
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--json" => {
                if json {
                    return Err(CommandError::Duplicate("--json"));
                }
                json = true;
            }
            "--all" => {
                if all {
                    return Err(CommandError::Duplicate("--all"));
                }
                all = true;
            }
            "--project" => {
                index += 1;
                let value = args
                    .get(index)
                    .filter(|v| !v.starts_with('-'))
                    .ok_or(CommandError::MissingValue("--project"))?;
                if project.replace(PathBuf::from(value)).is_some() {
                    return Err(CommandError::Duplicate("--project"));
                }
            }
            "--service" => {
                index += 1;
                let value = args
                    .get(index)
                    .filter(|v| !v.starts_with('-'))
                    .ok_or(CommandError::MissingValue("--service"))?;
                if service.replace(PathBuf::from(value)).is_some() {
                    return Err(CommandError::Duplicate("--service"));
                }
            }
            other if other.starts_with('-') => {
                return Err(CommandError::UnknownOption(other.to_owned()));
            }
            other => positionals.push(other),
        }
        index += 1;
    }

    let action = match positionals.as_slice() {
        [] | ["list"] if !all => MemoryAction::List,
        ["show", raw] if !all => {
            let name = MemoryName::parse(raw).map_err(|_| usage())?;
            MemoryAction::Show(name)
        }
        ["search", raw] if !all => {
            let query = validate_query(raw).ok_or_else(usage)?;
            MemoryAction::Search(query.to_owned())
        }
        ["clear"] if all => MemoryAction::ClearAll,
        ["clear", raw] if !all => {
            let name = MemoryName::parse(raw).map_err(|_| usage())?;
            MemoryAction::ClearOne(name)
        }
        _ => return Err(usage()),
    };

    Ok(MemoryCommand {
        action,
        project,
        service,
        json,
    })
}

fn usage() -> CommandError {
    CommandError::Memory("invalid memory arguments; see grapt memory --help")
}

pub(super) const HELP: &str = "\
usage: grapt memory [list] [--project <path>] [--service <root>] [--json]
       grapt memory show <name> [--project <path>] [--service <root>] [--json]
       grapt memory search <query> [--project <path>] [--service <root>] [--json]
       grapt memory clear (<name> | --all) [--project <path>] [--service <root>] [--json]

Inspect, search, or remove bounded per-workspace project memory stored under the
service root (outside the repository checkout).

Options:
  --project <path>  Workspace directory (default: current working directory).
  --service <root>  Service root (default: active user profile).
  --json            Emit structured JSON output.
  --all             With `clear`, remove all memory entries for this workspace.
  -h, --help        Show this help.";
