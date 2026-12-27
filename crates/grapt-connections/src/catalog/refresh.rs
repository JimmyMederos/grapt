//! A profile's cached copy of the public models.dev catalog, fetched after the
//! bundled snapshot was taken. The model inventory decides which of its
//! records it can use; this type only keeps the catalog's shape and bounds.
// Public metadata: models.dev, MIT; see licenses/models-dev/.
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use super::CatalogError;

mod source;
pub use source::{Answer, Source};

/// Where the public catalog is fetched from.
pub const SOURCE: &str = "https://models.dev/api.json";
/// The profile file holding the last fetched catalog and its validator.
pub const CACHE_FILE: &str = "models-dev-cache.json";
/// The most bytes a fetched catalog, or the cache holding it, may have.
pub const BYTE_CAP: usize = 24 * 1024 * 1024;
const MAX_PROVIDERS: usize = 1024;
const MAX_MODELS: usize = 65_536;

/// The catalog's providers keyed by id. Only what the inventory reads is
/// kept: each provider's id and its model records, held as their JSON text
/// so a catalog of several megabytes is never expanded into a value tree.
type Catalog = BTreeMap<String, Provider>;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Provider {
    id: String,
    models: BTreeMap<String, Box<RawValue>>,
}

impl Provider {
    fn same_models(&self, other: &Self) -> bool {
        self.models.len() == other.models.len()
            && self.models.iter().zip(&other.models).all(
                |((id, record), (other_id, other_record))| {
                    id == other_id && record.get() == other_record.get()
                },
            )
    }
}

/// One model record, read only for the identity its key must match.
#[derive(Deserialize)]
struct RecordId {
    id: String,
}

#[derive(Deserialize)]
struct CacheFile {
    etag: Option<String>,
    fetched_ms: i64,
    catalog: Catalog,
}

#[derive(Serialize)]
struct CacheFileRef<'a> {
    etag: Option<&'a str>,
    fetched_ms: i64,
    catalog: &'a Catalog,
}

/// The last catalog fetched, with what a conditional refetch needs.
#[derive(Clone, Debug)]
pub struct Cached {
    etag: Option<String>,
    fetched_ms: i64,
    catalog: Catalog,
}

impl PartialEq for Cached {
    fn eq(&self, other: &Self) -> bool {
        self.etag == other.etag && self.fetched_ms == other.fetched_ms && self.describes_same(other)
    }
}

impl Cached {
    /// A freshly fetched catalog, refused unless it has the catalog's shape.
    pub fn fetched(body: &[u8], etag: Option<&str>, fetched_ms: i64) -> Result<Self, CatalogError> {
        if body.len() > BYTE_CAP {
            return Err(CatalogError::Refused(
                "fetched model catalog exceeds its byte bound".into(),
            ));
        }
        let catalog = serde_json::from_slice(body).map_err(|error| {
            CatalogError::Parse(
                "fetched model catalog does not have the catalog's shape".into(),
                Some(Arc::new(error)),
            )
        })?;
        validate(&catalog)?;
        let etag = etag.filter(|tag| usable_etag(tag)).map(str::to_owned);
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

    /// Whether `other` holds the same catalog, whenever it was fetched: the
    /// same providers, each with the same model records, byte for byte.
    pub fn describes_same(&self, other: &Self) -> bool {
        self.catalog.len() == other.catalog.len()
            && self
                .catalog
                .iter()
                .zip(&other.catalog)
                .all(|((id, mine), (other_id, theirs))| id == other_id && mine.same_models(theirs))
    }

    /// The provider ids whose model records changed, including providers
    /// gained or lost. This small set can outlive the previous cache.
    pub fn changed_providers(&self, other: &Self) -> BTreeSet<String> {
        let changed = self
            .catalog
            .iter()
            .filter(|(id, before)| match other.catalog.get(*id) {
                Some(after) => !before.same_models(after),
                None => !before.models.is_empty(),
            });
        let new = other
            .catalog
            .iter()
            .filter(|(id, after)| !after.models.is_empty() && !self.catalog.contains_key(*id));
        changed.chain(new).map(|(id, _)| id.clone()).collect()
    }

    pub fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }

    pub fn fetched_ms(&self) -> i64 {
        self.fetched_ms
    }

    /// Read the profile's cache; an absent cache is `None`, an unusable one an error.
    pub fn read(root: &Path) -> Result<Option<Self>, CatalogError> {
        let path = root.join(CACHE_FILE);
        let bytes = match grapt_login::profile_security::read_owner_only_file(&path, BYTE_CAP) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(CatalogError::Io(
                    format!("{CACHE_FILE} is unreadable ({error}); delete it to fetch again"),
                    Arc::new(error),
                ))
            }
        };
        let file: CacheFile = serde_json::from_slice(&bytes).map_err(|error| {
            CatalogError::Parse(
                format!("{CACHE_FILE} is not a catalog cache ({error}); delete it to fetch again"),
                Some(Arc::new(error)),
            )
        })?;
        drop(bytes);
        let etag = match file.etag {
            None => None,
            Some(tag) if usable_etag(&tag) => Some(tag),
            Some(_) => {
                return Err(CatalogError::Refused(format!(
                    "{CACHE_FILE} has an invalid validator; delete it to fetch again"
                )))
            }
        };
        validate(&file.catalog).map_err(|error| {
            CatalogError::Refused(format!("{CACHE_FILE}: {error}; delete it to fetch again"))
        })?;
        Ok(Some(Self {
            etag,
            fetched_ms: file.fetched_ms,
            catalog: file.catalog,
        }))
    }

    /// Replace the profile's cache with this catalog.
    pub fn write(&self, root: &Path) -> Result<(), CatalogError> {
        let bytes = serde_json::to_vec(&CacheFileRef {
            etag: self.etag.as_deref(),
            fetched_ms: self.fetched_ms,
            catalog: &self.catalog,
        })
        .map_err(|error| {
            CatalogError::Encode(
                "model catalog cache cannot be encoded".into(),
                Arc::new(error),
            )
        })?;
        if bytes.len() > BYTE_CAP {
            return Err(CatalogError::Refused(
                "model catalog cache exceeds its byte bound".into(),
            ));
        }
        grapt_login::profile_security::replace_private_snapshot(root, CACHE_FILE, &bytes).map_err(
            |error| {
                CatalogError::Io(
                    format!("{CACHE_FILE} could not be written: {error}"),
                    Arc::new(error),
                )
            },
        )
    }

    /// The model records this catalog describes for `provider`, by model id,
    /// as JSON text for the caller to parse only the ones it uses.
    pub fn models(&self, provider: &str) -> Option<&BTreeMap<String, Box<RawValue>>> {
        self.catalog.get(provider).map(|row| &row.models)
    }
}

/// A validator a request header can carry.
fn usable_etag(tag: &str) -> bool {
    !tag.is_empty() && tag.len() <= 256 && tag.bytes().all(|byte| byte.is_ascii_graphic())
}

/// The catalog's shape: providers keyed by their id, each with models keyed
/// by theirs, within bounds.
fn validate(catalog: &Catalog) -> Result<(), CatalogError> {
    if catalog.is_empty() || catalog.len() > MAX_PROVIDERS {
        return Err(CatalogError::Refused(
            "model catalog provider count is outside its bound".into(),
        ));
    }
    let mut count = 0_usize;
    for (id, row) in catalog {
        if row.id != *id {
            return Err(CatalogError::Refused(format!(
                "model catalog provider {id} disagrees with its key"
            )));
        }
        count = count.saturating_add(row.models.len());
        if count > MAX_MODELS {
            return Err(CatalogError::Refused(
                "model catalog exceeds its model bound".into(),
            ));
        }
        if let Some((model, _)) = row.models.iter().find(|(model, record)| {
            serde_json::from_str::<RecordId>(record.get())
                .map_or(true, |record| record.id != **model)
        }) {
            return Err(CatalogError::Refused(format!(
                "model catalog record {id}/{model} disagrees with its key"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
