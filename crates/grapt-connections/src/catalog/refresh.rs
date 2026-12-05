//! A profile's cached copy of the public models.dev catalog, fetched after the
//! bundled snapshot was taken. It only describes models the profile's own
//! catalog lacks, for providers the profile is connected to; a record already
//! present always wins.
// Public metadata: models.dev, MIT; see licenses/models-dev/.
use serde_json::Value;
use std::path::Path;

/// Where the public catalog is fetched from.
pub const SOURCE: &str = "https://models.dev/api.json";
/// The profile file holding the last fetched catalog and its validator.
pub const CACHE_FILE: &str = "models-dev-cache.json";
/// The most bytes a fetched catalog, or the cache holding it, may have.
pub const BYTE_CAP: usize = 24 * 1024 * 1024;
const MAX_PROVIDERS: usize = 1024;
const MAX_MODELS: usize = 65_536;

/// The last catalog fetched, with what a conditional refetch needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Cached {
    etag: Option<String>,
    fetched_ms: i64,
    catalog: Value,
}

impl Cached {
    /// A freshly fetched catalog, refused unless it has the catalog's shape.
    pub fn fetched(body: &[u8], etag: Option<&str>, fetched_ms: i64) -> Result<Self, String> {
        if body.len() > BYTE_CAP {
            return Err("fetched model catalog exceeds its byte bound".into());
        }
        let catalog =
            serde_json::from_slice(body).map_err(|_| "fetched model catalog is not JSON")?;
        validate(&catalog)?;
        let etag = etag
            .filter(|tag| tag.len() <= 256 && tag.bytes().all(|byte| byte.is_ascii_graphic()))
            .map(str::to_owned);
        Ok(Self {
            etag,
            fetched_ms,
            catalog,
        })
    }

    /// The same catalog, confirmed unchanged by the source at `fetched_ms`.
    pub fn confirmed(mut self, fetched_ms: i64) -> Self {
        self.fetched_ms = fetched_ms;
        self
    }

    /// Whether `other` holds the same catalog, whenever it was fetched.
    pub fn describes_same(&self, other: &Self) -> bool {
        self.catalog == other.catalog
    }

    pub fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }

    pub fn fetched_ms(&self) -> i64 {
        self.fetched_ms
    }

    /// Read the profile's cache; an absent cache is `None`, an unusable one an error.
    pub fn read(root: &Path) -> Result<Option<Self>, String> {
        let path = root.join(CACHE_FILE);
        let bytes = match grapt_login::profile_security::read_owner_only_file(&path, BYTE_CAP) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{CACHE_FILE} is unreadable: {error}")),
        };
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| format!("{CACHE_FILE} is not JSON; delete it to fetch again"))?;
        let fetched_ms = value["fetched_ms"]
            .as_i64()
            .ok_or_else(|| format!("{CACHE_FILE} has no fetch time; delete it to fetch again"))?;
        let etag = match &value["etag"] {
            Value::Null => None,
            Value::String(tag) => Some(tag.clone()),
            _ => return Err(format!("{CACHE_FILE} has an invalid validator")),
        };
        let catalog = value["catalog"].clone();
        validate(&catalog).map_err(|error| format!("{CACHE_FILE}: {error}"))?;
        Ok(Some(Self {
            etag,
            fetched_ms,
            catalog,
        }))
    }

    /// Replace the profile's cache with this catalog.
    pub fn write(&self, root: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "etag": self.etag,
            "fetched_ms": self.fetched_ms,
            "catalog": self.catalog,
        }))
        .map_err(|_| "model catalog cache cannot be encoded")?;
        if bytes.len() > BYTE_CAP {
            return Err("model catalog cache exceeds its byte bound".into());
        }
        grapt_login::profile_security::replace_private_file(root, CACHE_FILE, &bytes)
            .map_err(|error| format!("{CACHE_FILE} could not be written: {error}"))
    }

    /// Add this catalog's records that `public` lacks, for `connected` providers.
    pub fn merge_into<'a>(&self, public: &mut Value, connected: impl IntoIterator<Item = &'a str>) {
        for provider in connected {
            let Some(models) = self.catalog[provider]["models"].as_object() else {
                continue;
            };
            let Some(existing) = public
                .get_mut(provider)
                .and_then(|row| row.get_mut("models"))
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            for (id, model) in models {
                existing.entry(id.clone()).or_insert_with(|| model.clone());
            }
        }
    }
}

/// The catalog's shape: providers keyed by their id, each with models keyed
/// by theirs, within bounds.
fn validate(catalog: &Value) -> Result<(), String> {
    let providers = catalog
        .as_object()
        .ok_or("model catalog must be an object")?;
    if providers.is_empty() || providers.len() > MAX_PROVIDERS {
        return Err("model catalog provider count is outside its bound".into());
    }
    let mut count = 0_usize;
    for (id, row) in providers {
        if row["id"].as_str() != Some(id.as_str()) {
            return Err(format!(
                "model catalog provider {id} disagrees with its key"
            ));
        }
        let models = row["models"]
            .as_object()
            .ok_or_else(|| format!("model catalog provider {id} has no models"))?;
        count = count.saturating_add(models.len());
        if count > MAX_MODELS {
            return Err("model catalog exceeds its model bound".into());
        }
        if let Some((model, _)) = models
            .iter()
            .find(|(model, row)| row["id"].as_str() != Some(model.as_str()))
        {
            return Err(format!(
                "model catalog record {id}/{model} disagrees with its key"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
