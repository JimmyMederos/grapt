//! Keep the profile's copy of the public model catalog current. A started
//! service fetches it once in the background, conditionally on the cached
//! copy's validator, and republishes its provider generation when a connected
//! listing's catalog changed. Startup never waits on the network. A failed
//! fetch keeps what was there. Each start reports why the cache adds less
//! than it holds.
use super::install::Prepared;
use super::*;
use grapt_connections::catalog::refresh::{Answer, Cached, Source};
use grapt_connections::catalog::CatalogError;

/// How long a fetched catalog counts as current before a start fetches again.
const FRESH_FOR_MS: i64 = 60 * 60 * 1000;
/// Set to any value to keep a service from fetching the public catalog.
pub(crate) const DISABLE_VARIABLE: &str = "GRAPT_DISABLE_MODELS_FETCH";

/// What one refresh did.
#[derive(Debug, PartialEq, Eq)]
enum Refreshed {
    /// The cached copy was fetched within the hour.
    Current,
    /// The source confirmed the cached copy.
    Confirmed,
    /// A different catalog replaced the cache, and a generation was published
    /// if a connected provider listing could change.
    Replaced { republished: bool },
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RepublishError {
    #[error("{0}")]
    Store(#[source] std::io::Error),
    #[error("{0}")]
    Prepare(#[source] std::io::Error),
}

#[derive(Debug, thiserror::Error)]
enum CatalogRefreshError {
    #[error("catalog cache reader stopped")]
    CacheReaderStopped,
    #[error("catalog reader stopped")]
    ReaderStopped,
    #[error("catalog cache writer stopped")]
    CacheWriterStopped,
    #[error("connection owner stopped")]
    OwnerStopped,
    #[error("models.dev confirmed a catalog this profile does not have")]
    UnexpectedUnchanged,
    #[error("{0}")]
    Catalog(#[from] CatalogError),
    #[error("{0}")]
    Republish(#[from] RepublishError),
}

/// Whether this build reaches the public catalog at all. Debug and test builds
/// never do, so no test binary or harness touches the public network; a
/// release build does unless the operator opts out.
fn fetches_public_catalog() -> bool {
    !cfg!(debug_assertions) && !cfg!(test) && std::env::var_os(DISABLE_VARIABLE).is_none()
}

/// Connections may change in flight. Keep the previous raw cache until we
/// can check the global listing bound against the current store snapshot.
enum Change {
    Confirmed,
    First,
    Providers {
        changed: std::collections::BTreeSet<String>,
        previous: Cached,
    },
}

impl Change {
    fn between(previous: Option<Cached>, fetched: &Cached) -> Self {
        match previous {
            None => Self::First,
            Some(old) if old.describes_same(fetched) => Self::Confirmed,
            Some(previous) => Self::Providers {
                changed: previous.changed_providers(fetched),
                previous,
            },
        }
    }

    fn affects_listings(
        &self,
        root: &Path,
        records: &Connections,
        catalog: &Cached,
    ) -> Result<bool, RepublishError> {
        // Codex uses only the profile even when an API key shares its catalog.
        let mut providers = records
            .connections
            .iter()
            .filter(|connection| {
                connection.family != grapt_connections::store::Family::ChatgptCodex
            })
            .map(|connection| connection.catalog_provider.as_str())
            .peekable();
        if providers.peek().is_none() {
            return Ok(false);
        }
        match self {
            Self::Confirmed => Ok(false),
            // A profile model may already exist but lack prices. The live
            // generation must acquire the first cache for those lookups.
            Self::First => {
                Ok(providers.any(|id| catalog.models(id).is_some_and(|models| !models.is_empty())))
            }
            Self::Providers { changed, previous } => {
                if providers.any(|id| changed.contains(id)) {
                    return Ok(true);
                }
                grapt_platform::ModelInventory::refresh_bound_changed(
                    root,
                    previous,
                    catalog,
                    records
                        .connections
                        .iter()
                        .map(|connection| connection.catalog_provider.as_str()),
                )
                .map_err(|error| RepublishError::Prepare(std::io::Error::other(error)))
            }
        }
    }
}

impl ConnectionSetup {
    /// Begin one background refresh on `runtime`, then report the cache's notices.
    pub(crate) fn start_catalog_refresh(self: &Arc<Self>, runtime: &tokio::runtime::Handle) {
        if !self.activate {
            return;
        }
        let owner = Arc::clone(self);
        let fetch = fetches_public_catalog();
        runtime.spawn(async move {
            if fetch {
                let refreshed = match Source::public() {
                    Ok(source) => owner.refresh_catalog(&source).await.map(drop),
                    Err(reason) => Err(CatalogRefreshError::Catalog(reason)),
                };
                if let Err(reason) = refreshed {
                    crate::diagnostics::report(format!("model catalog refresh skipped: {reason}"));
                }
            }
            let root = owner.root.clone();
            let notices = tokio::task::spawn_blocking(move || {
                grapt_platform::ModelInventory::refreshed_catalog_notices(&root)
            })
            .await
            .unwrap_or_else(|_| vec!["model catalog cache check stopped".into()]);
            for notice in notices {
                crate::diagnostics::report(notice);
            }
        });
    }

    async fn refresh_catalog(&self, source: &Source) -> Result<Refreshed, CatalogRefreshError> {
        let root = self.root.clone();
        // An unusable cache is fetched again in full and replaced; the start's
        // notices name what was wrong with it.
        let cached = tokio::task::spawn_blocking(move || Cached::read(&root))
            .await
            .map_err(|_| CatalogRefreshError::CacheReaderStopped)?
            .ok()
            .flatten();
        let now = grapt_store::SystemClock.now().as_millis();
        let current = |cached: &Cached| {
            let age = now.saturating_sub(cached.fetched_ms());
            (0..FRESH_FOR_MS).contains(&age)
        };
        if cached.as_ref().is_some_and(current) {
            return Ok(Refreshed::Current);
        }
        let answer = source.fetch(cached.as_ref().and_then(Cached::etag)).await?;
        let (catalog, change) = tokio::task::spawn_blocking(move || {
            Ok::<_, CatalogRefreshError>(match answer {
                Answer::Unchanged => (
                    cached
                        .ok_or(CatalogRefreshError::UnexpectedUnchanged)?
                        .confirmed(now),
                    Change::Confirmed,
                ),
                Answer::Body { bytes, etag } => {
                    let fetched = Cached::fetched(&bytes, etag.as_deref(), now)?;
                    let change = Change::between(cached, &fetched);
                    (fetched, change)
                }
            })
        })
        .await
        .map_err(|_| CatalogRefreshError::ReaderStopped)??;
        // Serialized with connection changes, which republish the same way.
        let permit = Arc::clone(&self.operations)
            .acquire_owned()
            .await
            .map_err(|_| CatalogRefreshError::OwnerStopped)?;
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            catalog.write(&owner.root)?;
            if matches!(change, Change::Confirmed) {
                return Ok(Refreshed::Confirmed);
            }
            let root = &owner.root;
            let republished = owner
                .republish_if(move |records| change.affects_listings(root, records, &catalog))?;
            Ok(Refreshed::Replaced { republished })
        })
        .await
        .map_err(|_| CatalogRefreshError::CacheWriterStopped)?
    }

    /// Publish a generation built from the current connections and catalog;
    /// whether there was one to publish.
    pub(super) fn republish(&self) -> Result<bool, RepublishError> {
        self.republish_if(|_| Ok(true))
    }

    /// Decide against the same store snapshot that will be published, under
    /// the connection operation permit. Release cache inputs before preparing.
    fn republish_if(
        &self,
        needed: impl FnOnce(&Connections) -> Result<bool, RepublishError>,
    ) -> Result<bool, RepublishError> {
        let Some(application) = self.application() else {
            return Ok(false);
        };
        let records = match Store::read_snapshot(&self.root).map_err(RepublishError::Store)? {
            Some(records) if !records.connections.is_empty() => records,
            _ => return Ok(false),
        };
        if !needed(&records)? {
            return Ok(false);
        }
        match self
            .prepare_generation(&records)
            .map_err(RepublishError::Prepare)?
        {
            Prepared::Update(_, generation) => {
                super::install::publish(&application, generation);
                Ok(true)
            }
            Prepared::Pending | Prepared::First(..) => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests;
