//! Bounded snapshot reads and catalog projection. Raw model records borrow the bounded
//! file buffer until the connected providers have been selected.
use super::*;
use std::io::Read;

pub(super) const FILE: &str = "model-catalog.json";

pub(super) fn parse(bytes: &[u8]) -> Result<ProfileCatalog<'_>, InventoryError> {
    check_size(FILE, bytes)?;
    ProfileCatalog::parse(bytes).map_err(malformed)
}

fn malformed(source: serde_json::Error) -> InventoryError {
    InventoryError::Malformed {
        name: FILE.to_owned(),
        source,
    }
}

pub(super) fn record(raw: &serde_json::value::RawValue) -> Result<Value, InventoryError> {
    serde_json::from_str(raw.get()).map_err(malformed)
}

/// A profile's `model-catalog.json`; an absent catalog is `None`.
pub(super) fn optional_bytes(root: &Path) -> Result<Option<Vec<u8>>, InventoryError> {
    match std::fs::symlink_metadata(root.join(FILE)) {
        Ok(metadata) if metadata.is_file() => read_bytes(root, FILE).map(Some),
        Ok(_) => Err(InventoryError::NotAFile {
            name: FILE.to_owned(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(InventoryError::Unreadable {
            name: FILE.to_owned(),
            source: error,
        }),
    }
}

/// The same provider set must participate in both listing composition and
/// refresh admission, including managed connections missing from the profile.
pub(super) fn for_listings<'a, 'id>(
    bytes: Option<&'a [u8]>,
    ids: impl Iterator<Item = &'id str>,
) -> Result<ProfileCatalog<'a>, InventoryError> {
    let mut public = parse(bytes.unwrap_or(b"{}"))?;
    let providers = public
        .providers
        .as_object_mut()
        .ok_or(InventoryError::CatalogNotObject)?;
    for id in ids {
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
    Ok(public)
}

/// Count the union of the profile and supplement for every provider before
/// expanding records. For in-memory inputs the models are already in the row.
pub(super) fn project(
    mut public: ProfileCatalog<'_>,
    connected: &BTreeSet<&str>,
) -> Result<serde_json::Map<String, Value>, InventoryError> {
    let Value::Object(mut providers) = public.providers else {
        return Err(InventoryError::CatalogNotObject);
    };
    if providers.is_empty() || providers.len() > MAX_PROVIDERS {
        return Err(InventoryError::OutsideBound("model catalog provider count"));
    }
    let mut count = 0usize;
    for (id, row) in &providers {
        if row.get("id").and_then(Value::as_str) != Some(id.as_str()) {
            return Err(InventoryError::ProviderIdentityDisagrees { id: id.clone() });
        }
        let models = row
            .get("models")
            .and_then(Value::as_object)
            .ok_or_else(|| InventoryError::ProviderWithoutModels { id: id.clone() })?;
        count += models.len();
        if let Some(raw) = public.models.get(id) {
            count += raw.len() - models.keys().filter(|key| raw.contains_key(*key)).count();
        }
        if count > MAX_MODELS {
            return Err(InventoryError::ExceedsBound {
                what: "model catalog",
                bound: "its model bound",
            });
        }
    }
    for (id, row) in &mut providers {
        if !connected.contains(id.as_str()) {
            if let Some(fields) = row.as_object_mut() {
                fields.remove("models");
            }
        } else if let Some(raw) = public.models.remove(id) {
            let models = row["models"]
                .as_object_mut()
                .ok_or_else(|| InventoryError::ProviderWithoutModels { id: id.clone() })?;
            // An existing profile record always wins over the supplement.
            for (key, value) in raw {
                models.insert(key, record(value)?);
            }
        }
    }
    Ok(providers)
}

pub(super) fn read_listing(root: &Path, name: &str) -> Result<Value, InventoryError> {
    decode_listing(name, &read_bytes(root, name)?)
}

pub(super) fn read_bytes(root: &Path, name: &str) -> Result<Vec<u8>, InventoryError> {
    let path = root.join(name);
    let file = std::fs::File::open(&path).map_err(|error| InventoryError::Unreadable {
        name: name.to_owned(),
        source: error,
    })?;
    if !file
        .metadata()
        .map_err(|source| InventoryError::Io {
            step: "metadata",
            source,
        })?
        .is_file()
    {
        return Err(InventoryError::NotAFile {
            name: name.to_owned(),
        });
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| InventoryError::Io {
            step: "read",
            source,
        })?;
    Ok(bytes)
}

fn check_size(name: &str, bytes: &[u8]) -> Result<(), InventoryError> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(InventoryError::TooLarge {
            name: name.to_owned(),
        });
    }
    Ok(())
}

pub(super) fn decode_listing(name: &str, bytes: &[u8]) -> Result<Value, InventoryError> {
    check_size(name, bytes)?;
    serde_json::from_slice(bytes).map_err(|error| InventoryError::Malformed {
        name: name.to_owned(),
        source: error,
    })
}
