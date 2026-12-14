//! Explicit hook import keeps the existing hook validator and config publisher.
//! Source-event filtering applies to imported hooks.
//! Copyright 2025 OpenAI. Apache-2.0 (licenses/openai-codex/).
use crate::hooks::HookSettings;
use crate::wire_dto::invalid;
use grapt_api::wire::{HookImportResponseDto, InvalidRequestErrorDto};
use grapt_extensions::user_config::file;
use grapt_extensions::{CatalogDocument, CatalogEnvironment};
use serde_json::{Map, Value};
use std::{collections::BTreeSet, path::Path};

/// The hooks a request imports and the hook events its selected sources
/// already declare, refused in the order a reader would meet each problem.
pub(crate) fn accepted(
    hooks: &str,
    documents: &[CatalogDocument],
) -> Result<(Map<String, Value>, BTreeSet<String>), InvalidRequestErrorDto> {
    let hooks: Map<String, Value> = serde_json::from_str(hooks)
        .map_err(|_| invalid("import hooks must be a JSON event object"))?;
    let mut existing = BTreeSet::new();
    for document in documents {
        if let Some(events) = document.value.get("hooks") {
            for (name, _) in events
                .value()
                .as_object()
                .ok_or_else(|| invalid("existing hooks must be an object"))?
            {
                existing.insert(name.value().as_str().to_owned());
            }
        }
    }
    for event in hooks.keys() {
        crate::hooks::Event::parse(event)
            .map_err(|_| invalid("source contains an unsupported hook event"))?;
    }
    Ok((hooks, existing))
}

/// Import `hooks` into the user configuration for `location`: a dry run
/// reports what would change, and an applied run publishes it. Blocking.
pub(crate) fn import(
    environment: CatalogEnvironment,
    location: &str,
    hooks: Map<String, Value>,
    existing: &BTreeSet<String>,
    apply: bool,
) -> Result<HookImportResponseDto, InvalidRequestErrorDto> {
    check_origin(&environment, location).map_err(invalid)?;
    let (additions, skipped) = partition(hooks, existing);
    // Even a dry run goes through the actual hook shape/bounds validator.
    validate(
        &serde_json::to_vec(&serde_json::json!({"hooks":additions}))
            .map_err(|_| invalid("cannot encode hooks"))?,
        &grapt_extensions::legacy_names::config_jsonc(&environment.config),
        &environment,
    )
    .map_err(invalid)?;
    if !apply {
        return response(additions.keys().cloned().collect(), skipped).map_err(invalid);
    }
    file::publish_typed(
        environment,
        |before, path, environment| -> Result<_, String> {
            check_origin(&environment, location)?;
            let mut edited = edit(before, additions)?;
            edited.skipped.extend(skipped);
            validate(&edited.output, path, &environment)?;
            Ok((edited.output, response(edited.imported, edited.skipped)?))
        },
    )
    .map_err(|error| invalid(error.to_string()))?
    .map_err(invalid)
}

fn partition(
    hooks: Map<String, Value>,
    existing: &BTreeSet<String>,
) -> (Map<String, Value>, Vec<String>) {
    let mut additions = Map::new();
    let mut skipped = Vec::new();
    for (event, groups) in hooks {
        if existing.contains(&event) {
            skipped.push(event);
        } else {
            additions.insert(event, groups);
        }
    }
    (additions, skipped)
}

pub(crate) fn check_origin(environment: &CatalogEnvironment, location: &str) -> Result<(), String> {
    if environment.config.components().any(|part| {
        let part = part.as_os_str().to_string_lossy();
        grapt_extensions::legacy_names::PROJECT_DIRECTORIES
            .iter()
            .any(|name| part.eq_ignore_ascii_case(name))
    }) {
        return Err("hook imports require user configuration outside a repository profile".into());
    }
    let existing = environment
        .config
        .ancestors()
        .find(|path| path.exists())
        .ok_or("hook import config parent is unavailable")?;
    let origin = grapt_extensions::source_origin(
        existing,
        grapt_plugin::PluginOrigin::UserGlobal,
        Path::new(location),
        environment.service_root(),
    )
    .map_err(|error| error.to_string())?;
    if !grapt_extensions::user_owned(origin) {
        return Err(
            "hook imports require user configuration outside the project and its repositories"
                .into(),
        );
    }
    Ok(())
}

fn validate(bytes: &[u8], path: &Path, environment: &CatalogEnvironment) -> Result<(), String> {
    let value = grapt_config::decode(
        bytes,
        grapt_extensions::bounds().map_err(|error| error.to_string())?,
    )
    .map_err(|_| "hook import configuration is malformed")?
    .into_value();
    // This route is an authenticated operator's explicit configuration write,
    // not a project binding. The publisher still refuses repository profiles.
    let document = CatalogDocument {
        directory: environment.config.clone(),
        source: path.to_string_lossy().into_owned(),
        origin: grapt_plugin::PluginOrigin::UserGlobal,
        value,
    };
    HookSettings::from_sources(&[document])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn response(imported: Vec<String>, skipped: Vec<String>) -> Result<HookImportResponseDto, String> {
    serde_json::from_value(serde_json::json!({"imported":imported,"skipped":skipped}))
        .map_err(|_| "hook import result exceeds its bounds".into())
}

struct Edited {
    output: Vec<u8>,
    imported: Vec<String>,
    skipped: Vec<String>,
}

fn edit(before: &[u8], hooks: Map<String, Value>) -> Result<Edited, String> {
    let mut output = String::from_utf8(before.to_vec()).map_err(|_| "user config is not UTF-8")?;
    let mut imported = Vec::new();
    let mut skipped = Vec::new();
    for (event, groups) in hooks {
        let document = grapt_config::decode(
            output.as_bytes(),
            grapt_extensions::bounds().map_err(|error| error.to_string())?,
        )
        .map_err(|_| "user config is malformed")?;
        if document
            .value()
            .get("hooks")
            .and_then(|hooks| hooks.value().get(&event))
            .is_some()
        {
            skipped.push(event);
            continue;
        }
        let encoded =
            serde_json::to_string(&groups).map_err(|_| "hook groups cannot be encoded")?;
        grapt_extensions::user_config::edit::change(
            &mut output,
            &document,
            &["hooks", &event],
            Some(&encoded),
        )
        .map_err(|error| error.to_string())?;
        if output.len() > grapt_extensions::DOCUMENT_BYTES {
            return Err("hook import exceeds the user config document bound".into());
        }
        imported.push(event);
    }
    Ok(Edited {
        output: output.into_bytes(),
        imported,
        skipped,
    })
}
