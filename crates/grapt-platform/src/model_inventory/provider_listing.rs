//! Metadata from an account's own provider listing, including local endpoints.
use super::*;

mod endpoint_fields;

/// A profile's `model-catalog.json`; an absent catalog is `None`.
fn public_catalog(root: &Path) -> Result<Option<Value>, InventoryError> {
    match std::fs::symlink_metadata(root.join("model-catalog.json")) {
        Ok(metadata) if metadata.is_file() => read(root, "model-catalog.json").map(Some),
        Ok(_) => Err(InventoryError::NotAFile {
            name: "model-catalog.json".to_owned(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(InventoryError::Unreadable {
            name: "model-catalog.json".to_owned(),
            source: error,
        }),
    }
}

/// One model's record in a profile's `model-catalog.json`, read as the
/// provider-listing inventory reads it: an absent catalog or model has no record.
pub fn catalog_model(
    root: &Path,
    provider: &str,
    model: &str,
) -> Result<Option<Value>, InventoryError> {
    let Some(mut catalog) = public_catalog(root)? else {
        return Ok(None);
    };
    let pointer = format!(
        "/{}/models/{}",
        provider.replace('~', "~0").replace('/', "~1"),
        model.replace('~', "~0").replace('/', "~1")
    );
    let Some(record) = catalog.pointer_mut(&pointer).map(Value::take) else {
        return Ok(None);
    };
    if record.get("id").and_then(Value::as_str) != Some(model) {
        return Err(InventoryError::CatalogModelIdentityDisagrees {
            provider: provider.to_owned(),
            model: model.to_owned(),
        });
    }
    Ok(Some(record))
}

impl ModelInventory {
    /// A generic OpenAI-compatible account needs no composed public catalog.
    /// Its bounded discovery snapshot still defines its own available models.
    pub(crate) fn load_provider_lists(
        root: &Path,
        accounts: &[InventoryAccount],
        selected: &ModelId,
        family: &ModelFamilyId,
        window: Option<u64>,
        replacement: Option<(&ProviderId, &[u8])>,
    ) -> Result<Self, InventoryError> {
        check_account_count(accounts.len())?;
        let mut public = public_catalog(root)?.unwrap_or_else(|| serde_json::json!({}));
        let providers = public
            .as_object_mut()
            .ok_or(InventoryError::CatalogNotObject)?;
        for account in accounts {
            let id = account.catalog_provider.as_str();
            if id == "cloudflare-ai-gateway" && !providers.contains_key(id) {
                providers.insert(
                    id.into(),
                    grapt_connections::catalog::cloudflare::metadata()?,
                );
            }
            providers
                .entry(id.to_owned())
                .or_insert_with(|| serde_json::json!({"id":id,"name":id,"models":{}}));
        }
        let mut inventory = Self::load_with_public(root, public, accounts, window, replacement)?;
        if let Some(primary) = accounts.first() {
            for model in &mut inventory.available {
                if model.provider() == &primary.provider
                    && model.id() == selected
                    && model.metadata.get("family").is_none()
                {
                    model.metadata["family"] = family.as_str().into();
                    model.metadata["family_source"] = "configuration".into();
                }
            }
        }
        Ok(inventory)
    }

    pub(super) fn admit_listing(
        provider: &ProviderId,
        models: &serde_json::Map<String, Value>,
        account: &Value,
        available: &mut Vec<ConnectedModel>,
    ) -> Result<(), InventoryError> {
        if account.get("has_more").and_then(Value::as_bool) == Some(true) {
            return Err(InventoryError::ListingPaginated);
        }
        let listed =
            account
                .get("data")
                .and_then(Value::as_array)
                .ok_or(InventoryError::MustContain {
                    what: "account model listing",
                    array: "data",
                })?;
        if listed.len() > MAX_ACCOUNT_MODELS {
            return Err(InventoryError::ExceedsBound {
                what: "account model count",
                bound: "its bound",
            });
        }
        let mut seen = BTreeSet::new();
        for row in listed {
            let raw = row
                .get("id")
                .and_then(Value::as_str)
                .ok_or(InventoryError::HasNo {
                    what: "account model",
                    missing: "identity",
                })?;
            let id = ModelId::new(raw).ok_or(InventoryError::Invalid("account model identity"))?;
            if !seen.insert(raw) {
                return Err(InventoryError::RepeatedModel);
            }
            if available.len() >= MAX_ISSUABLE_RECORDS {
                return Err(InventoryError::ExceedBound {
                    what: "configured accounts",
                    bound: "the issuable model bound",
                });
            }
            let mut metadata = listing_metadata(provider, models, raw, row)?;
            // A listing row may state its own catalogue facts beside the
            // identity; only reported fields become metadata.
            endpoint_fields::apply(&mut metadata, row);
            let context = listing_context(&mut metadata, row)?;
            let (variants, effort_passthrough) =
                reasoning::choices(provider.as_str(), raw, row, Some(&metadata))?;
            let default_variant = reasoning::default_for(provider.as_str(), raw, row, &variants)?;
            let image_input = image_capabilities::supports_images(&metadata, None)?;
            available.push(ConnectedModel {
                provider: provider.clone(),
                id,
                metadata,
                context,
                variants,
                effort_passthrough,
                default_variant,
                responses: ResponsesCapabilities::default(),
                thinking: listing_thinking(provider, raw, row)?,
                images: ImageCapabilities {
                    input: image_input,
                    original_detail: false,
                },
            });
        }
        if listed.is_empty() {
            return Err(InventoryError::HasNo {
                what: "connected account",
                missing: "listed models",
            });
        }
        Ok(())
    }
}

fn listing_metadata(
    provider: &ProviderId,
    models: &serde_json::Map<String, Value>,
    raw: &str,
    row: &Value,
) -> Result<Value, InventoryError> {
    let is_azure = matches!(provider.as_str(), "azure" | "azure-cognitive-services");
    let catalog_id = match row.get("catalog_model_id") {
        Some(value) if is_azure => value
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .ok_or(InventoryError::Invalid("Azure deployment catalog identity"))?,
        _ => raw,
    };
    let mut metadata = match models.get(catalog_id) {
        Some(value) if value.get("id").and_then(Value::as_str) == Some(catalog_id) => value.clone(),
        Some(_) => return Err(InventoryError::CatalogIdentityDisagrees),
        None if is_azure && row.get("catalog_model_id").is_some() => {
            return Err(InventoryError::AbsentFromCatalog("Azure deployment model"))
        }
        None => unknown_metadata(raw, row)?,
    };
    if catalog_id != raw {
        metadata["id"] = raw.into();
        metadata["catalog_model_id"] = catalog_id.into();
    }
    Ok(metadata)
}

fn listing_context(metadata: &mut Value, row: &Value) -> Result<Option<u64>, InventoryError> {
    let catalog_context = match metadata.get("limit") {
        None | Some(Value::Null) => None,
        Some(limit) => {
            let value = limit
                .as_object()
                .ok_or(InventoryError::NotObject("model limits"))?
                .get("context");
            // models.dev uses zero for image-only models with no
            // reported text context. Keep them listed, never runnable
            // on an invented capacity.
            if value.and_then(Value::as_u64) == Some(0) {
                None
            } else {
                positive(value, "catalog context limit")?
            }
        }
    };
    let live_context = positive(row.get("max_model_len"), "provider max_model_len")?;
    // An endpoint-reported context length never widens an explicitly
    // configured window; it can only tighten it, like a catalog limit.
    // A malformed report is remote data, so that field stays unknown
    // rather than refusing a listing that was already valid.
    let reported_context = optional_positive(row.get("context_length")).filter(|value| *value > 0);
    let context = match (catalog_context, live_context) {
        (Some(catalog), Some(live)) => Some(catalog.min(live)),
        (catalog, live) => live.or(catalog),
    };
    let context = match (context, reported_context) {
        (Some(known), Some(reported)) => Some(known.min(reported)),
        (known, reported) => known.or(reported),
    };
    if let Some(context) = context {
        if metadata.get("limit").is_none_or(Value::is_null) {
            metadata["limit"] = serde_json::json!({});
        }
        metadata["limit"]["context"] = context.into();
    }
    Ok(context)
}

fn listing_thinking(
    provider: &ProviderId,
    raw: &str,
    row: &Value,
) -> Result<Option<AnthropicThinkingMode>, InventoryError> {
    if provider.as_str() == "google-vertex-anthropic" {
        thinking::mode(raw.split_once('@').map_or(raw, |(native, _)| native), row)
    } else if provider.as_str() == "anthropic" {
        thinking::mode(raw, row)
    } else {
        Ok(None)
    }
}

/// A remote optional value no consumer can read stays absent.
fn optional_positive(value: Option<&Value>) -> Option<u64> {
    value?.as_u64()
}

fn positive(value: Option<&Value>, field: &'static str) -> Result<Option<u64>, InventoryError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().filter(|value| *value > 0).map(Some).ok_or(
            InventoryError::HasAnInvalid {
                what: "a listed model",
                field,
            },
        ),
    }
}

fn unknown_metadata(model: &str, row: &Value) -> Result<Value, InventoryError> {
    let name = match row.get("display_name") {
        None => model,
        Some(value) => value
            .as_str()
            .filter(|name| !name.is_empty() && name.len() <= 256)
            .ok_or(InventoryError::HasAnInvalid {
                what: "a listed model",
                field: "display name",
            })?,
    };
    // Missing modalities/tool flags project as null in the public model DTO.
    // A listing's id and context length do not establish other capabilities.
    Ok(
        serde_json::json!({"id":model,"name":name,"metadata_source":"provider-listing",
        "limit":{"context":null,"output":null}}),
    )
}

#[cfg(test)]
mod tests;
