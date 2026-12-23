//! Import MCP server definitions from existing agent configurations.
//!
//! Definitions are read from the source tool's files, checked against the
//! configuration-only route (which starts no peer), and written one by one
//! through the existing `mcp add` writer. That writer edits user
//! configuration, which applies to every project, so a repository's
//! `.mcp.json` is never a source. A report shows the exact argv a local
//! server runs, and never an environment value, a header value or a full
//! URL. The file reads and entry parsing live in `mcp_source`.
use crate::command::import::{ImportCommand, ImportSource};
use crate::{ApiClient, CliLimits, ServiceDiscovery};
use grapt_api::wire::{McpConfigScope, McpConfigurationRequestDto};
use std::collections::BTreeSet;

use super::mcp_source::{read_source, Imported, McpImportError};

#[cfg(test)]
use super::mcp_source::remote_entry;

use super::{literal, repository_rows, ImportError};

pub(crate) async fn report(
    command: ImportCommand,
    limits: CliLimits,
) -> Result<Vec<String>, ImportError> {
    let ImportCommand {
        source,
        service_root,
        directory,
        apply,
        ..
    } = command;
    let service_root = service_root.ok_or(ImportError::McpService)?;
    let project = directory.or_else(|| {
        std::env::current_dir()
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
    });
    let (read, unread) = tokio::task::spawn_blocking(move || {
        let repository = project
            .filter(|_| source == ImportSource::Claude)
            .map(|project| std::path::Path::new(&project).join(".mcp.json"));
        let advice = "repository servers never become user servers; to use one here, declare it in the project's grapt.jsonc and run /mcp approve";
        (read_source(source), repository_rows(repository, advice))
    })
    .await
    .map_err(ImportError::McpReader)?;
    let read = read.map_err(ImportError::McpSource)?;
    let mut entries = read.entries;
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    let plan = Plan {
        entries,
        refused: read.refused,
    };
    let mut rows: Vec<_> = plan
        .refused
        .iter()
        .map(|(name, reason)| refused_line(name, &reason.to_string()))
        .chain(unread)
        .collect();
    if plan.entries.is_empty() {
        rows.push(source_finding(source, !plan.refused.is_empty()));
        return Ok(rows);
    }
    // The user's servers are read and written from the profile's own location:
    // asked from the repository, its configuration would be merged in, and
    // could hide a server by name or stop the import by being malformed.
    let location = std::path::absolute(&service_root)
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
        .ok_or(ImportError::McpService)?;
    let discovery = ServiceDiscovery::try_new(service_root, env!("CARGO_PKG_VERSION"))?;
    let service = discovery.discover().await?;
    let client = ApiClient::from_discovered(&service, limits).map_err(ImportError::Client)?;
    let existing = client
        .mcp_configuration_list(Some(&location))
        .await
        .map_err(ImportError::McpList)?;
    let existing_names: BTreeSet<String> = existing
        .data()
        .get()
        .as_slice()
        .iter()
        .filter(|row| matches!(row.scope().get(), McpConfigScope::User))
        .map(|row| row.name().get().as_str().to_owned())
        .collect();
    let adds = plan.adds(&existing_names);
    let present = plan.entries.len() - adds.len();
    rows.insert(0, plan_header(source, adds.len(), present, apply));
    for row in &adds {
        if apply {
            add_server(&client, &location, row).await?;
        }
        rows.extend(server_rows(row, apply));
    }
    if present > 0 {
        rows.push(format!("skipped {present} already present"));
    }
    Ok(rows)
}

async fn add_server(client: &ApiClient, location: &str, row: &Imported) -> Result<(), ImportError> {
    let request = McpConfigurationRequestDto::Add {
        config: serde_json::from_value(row.config.clone())
            .map_err(ImportError::McpConfiguration)?,
    };
    client
        .mcp_configuration(&row.name, Some(location), &request)
        .await
        .map_err(|source| ImportError::McpAdd {
            name: row.name.clone(),
            source,
        })
}

/// The server and, for a local one, everything that decides what it executes.
/// Environment names show because one such as `NODE_OPTIONS` can load code;
/// their values are often secrets and stay out.
fn server_rows(row: &Imported, apply: bool) -> Vec<String> {
    let mut rows = vec![format!(
        "{} {} ({})",
        if apply { "added" } else { "would add" },
        row.name.escape_debug(),
        row.transport
    )];
    if let Some(command) = row.config.get("command") {
        rows.push(format!("  runs {}", literal(command)));
        if let Some(cwd) = row.config.get("cwd") {
            rows.push(format!("  in {}", literal(cwd)));
        }
        let names: Vec<_> = row
            .config
            .get("environment")
            .and_then(serde_json::Value::as_object)
            .into_iter()
            .flat_map(|environment| environment.keys().cloned())
            .collect();
        if !names.is_empty() {
            rows.push(format!(
                "  sets {} (values not shown)",
                literal(&names.into())
            ));
        }
    }
    rows
}

fn refused_line(name: &str, reason: &str) -> String {
    format!("refused {}: {reason}", name.escape_debug())
}

fn source_finding(source: ImportSource, refused_only: bool) -> String {
    let wherefrom = match source {
        ImportSource::Claude => "~/.claude.json",
        ImportSource::Codex => "~/.codex/config.toml",
    };
    if refused_only {
        format!(
            "import mcp from {}: no importable servers in {wherefrom}",
            source.label()
        )
    } else {
        format!("No MCP servers found in {wherefrom}.")
    }
}

struct Plan {
    entries: Vec<Imported>,
    refused: Vec<(String, McpImportError)>,
}

impl Plan {
    fn adds(&self, existing: &BTreeSet<String>) -> Vec<Imported> {
        self.entries
            .iter()
            .filter(|entry| !existing.contains(&entry.name))
            .cloned()
            .collect()
    }
}

fn plan_header(source: ImportSource, adds: usize, present: usize, apply: bool) -> String {
    format!(
        "import mcp from {} ({}): {adds} to add, {present} already present",
        source.label(),
        if apply { "apply" } else { "dry run" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_sorts_and_skips_names_the_service_already_declares() {
        let entry = |name: &str| Imported {
            name: name.to_owned(),
            transport: "local",
            config: serde_json::json!({}),
        };
        let plan = Plan {
            entries: {
                let mut entries = vec![entry("zeta"), entry("alpha"), entry("mid")];
                entries.sort_by(|left, right| left.name.cmp(&right.name));
                entries
            },
            refused: Vec::new(),
        };
        let existing: BTreeSet<String> = ["mid", "ghost"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        let adds: Vec<String> = plan
            .adds(&existing)
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(adds, vec!["alpha", "zeta"]);
        assert_eq!(
            plan_header(ImportSource::Claude, 2, 1, false),
            "import mcp from claude (dry run): 2 to add, 1 already present"
        );
        assert_eq!(
            plan_header(ImportSource::Codex, 2, 1, true),
            "import mcp from codex (apply): 2 to add, 1 already present"
        );
    }

    #[test]
    fn report_lines_escape_names_and_carry_no_url_or_secret_material(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = serde_json::json!({
            "type": "remote",
            "url": "https://host.example/mcp?api_key=leak",
            "headers": {"Authorization": "Bearer secret"},
        });
        let object = fixture.as_object().ok_or("fixture must be an object")?;
        match remote_entry("bad\u{1b}name", object) {
            Err(refused) => assert_eq!(refused.to_string(), "server name is invalid"),
            Ok(_) => panic!("an invalid name must be refused"),
        }
        let remote = remote_entry("docs", object)?;
        assert_eq!(server_rows(&remote, true), ["added docs (remote)"]);
        let local = Imported {
            name: "tool".to_owned(),
            transport: "local",
            config: serde_json::json!({
                "command": ["sh", "-c", "a\u{1b}[2K\u{202e}\u{7f}\nb"],
                "cwd": "tools",
                "environment": {"NODE_OPTIONS": "secret"},
            }),
        };
        assert_eq!(
            server_rows(&local, false),
            [
                "would add tool (local)",
                r#"  runs ["sh","-c","a\u001b[2K\u{202e}\u{7f}\nb"]"#,
                r#"  in "tools""#,
                r#"  sets ["NODE_OPTIONS"] (values not shown)"#,
            ]
        );
        assert_eq!(
            refused_line("bad\u{1b}name", "transport is not supported"),
            "refused bad\\u{1b}name: transport is not supported"
        );
        Ok(())
    }
}
