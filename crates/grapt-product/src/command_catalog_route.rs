//! Resolve the authenticated command catalog and apply its view policy.
use std::path::{Path, PathBuf};

use grapt_api::wire::{ApplicationFuture, InvalidRequestErrorDto, ProjectCurrentLocationQueryDto};
use grapt_extensions::mcp::catalog_events;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::application::{session_catalog, ServerApplication};
use crate::locations;
use crate::wire_dto::{decode, invalid};
use crate::{
    catalog_mcp,
    catalogs::{commands_with_source, skill_source_warnings, skill_sources, strip_source},
};

pub(crate) fn response<T: DeserializeOwned + Send + 'static>(
    application: ServerApplication,
    query: ProjectCurrentLocationQueryDto,
    inspection: bool,
) -> ApplicationFuture<T, InvalidRequestErrorDto> {
    Box::pin(async move {
        let selection = session_catalog::select(&application, &query)
            .await
            .map_err(invalid)?;
        let location = &selection.location;
        let sources = &selection.sources;
        let skill_sources =
            skill_sources(sources, Path::new(&location.directory)).map_err(invalid)?;
        let roots = skill_sources
            .iter()
            .filter(|source| source["type"] == "directory")
            .filter_map(|source| source["path"].as_str().map(PathBuf::from))
            .collect();
        let watch = application.skills_watch.clone();
        let directory = location.directory.clone();
        let watch_warning = tokio::task::spawn_blocking(move || watch.track(&directory, roots))
            .await
            .map_err(crate::skills_watch::WatchError::Task)
            .and_then(|result| result)
            .err()
            .map(|error| {
                format!(
                    "Automatic skill refresh unavailable; /commands reloads: {}",
                    error.to_string().chars().take(512).collect::<String>()
                )
            });
        let originals =
            commands_with_source(sources, &location.project_directory).map_err(invalid)?;
        let plain: Vec<Value> = originals.iter().cloned().map(strip_source).collect();
        let transformed = application
            .plugins
            .transform_current("command", json!({"items":plain}))
            .await
            .map_err(invalid)?;
        let items = transformed
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("plugin command transform removed the item list"))?;
        // A transform cannot forge provenance or replace a built-in. Changed plugin
        // templates have no file-backed provenance and remain unavailable.
        let mut rows = Vec::new();
        for original in originals {
            let origin = original
                .get("_origin")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("command origin is absent"))?;
            let source = original
                .get("_source")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("command source is absent"))?;
            let command = strip_source(original.clone());
            let mut row = json!({"command":command,"origin":origin,"source":source});
            if let Some(paths) = original.get("_claude") {
                row["claude"] = paths.clone();
            }
            if origin != "builtin" && !items.iter().any(|item| item == &command) {
                row["unavailable"] =
                    json!("Plugin changed the template; file provenance cannot be verified");
            } else if origin == "project" {
                let repository =
                    locations::repository_root(Path::new(&location.directory)).map_err(invalid)?;
                let trusted = repository.as_ref().is_some_and(|root| {
                    grapt_platform::profile_configuration::repository_is_approved(
                        root,
                        Path::new(source),
                    )
                });
                if !trusted {
                    row["unavailable"] = json!("Repository is not trusted for its current profile contents; open it with an approved repository profile");
                }
            }
            if inspection {
                rows.push(row);
            } else {
                let mut command = command;
                if origin != "builtin" {
                    if let Some(fields) = command.as_object_mut() {
                        for name in ["agent", "model", "subtask"] {
                            fields.remove(name);
                        }
                    }
                    command["template"] = json!("");
                    command["description"] = json!("Unavailable here: use a client with command provenance preview and confirmation");
                }
                rows.push(command);
            }
        }
        let mut value = json!({"location":location.wire()});
        if inspection {
            let mut warnings = skill_source_warnings(&skill_sources).map_err(invalid)?;
            warnings.extend(watch_warning);
            let warnings = catalog_mcp::append(&application, &selection, &mut rows, warnings).await;
            value["warnings"] = json!(warnings);
            value["mcp_scope"] = json!(catalog_events::scope(&selection.registry_key));
        }
        selection
            .validate_current(&application)
            .await
            .map_err(invalid)?;
        value["data"] = json!(rows);
        decode(value).map_err(invalid)
    })
}
