//! Keep the profile's copy of the public model catalog current. A started
//! service fetches it once in the background, conditionally on the cached
//! copy's validator, and republishes its provider generation when the catalog
//! changed. Startup never waits on the network, and a failed fetch keeps what
//! was there. Each start reports, once, why the cache adds less than it holds.
use super::install::Prepared;
use super::*;
use grapt_connections::catalog::refresh::{Answer, Cached, Source};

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
    /// if the service had one to republish.
    Replaced { republished: bool },
}

/// Whether this build reaches the public catalog at all. Debug and test builds
/// never do, so no test binary or harness touches the public network; a
/// release build does unless the operator opts out.
fn fetches_public_catalog() -> bool {
    !cfg!(debug_assertions) && !cfg!(test) && std::env::var_os(DISABLE_VARIABLE).is_none()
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
                    Err(reason) => Err(reason.to_string()),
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

    async fn refresh_catalog(&self, source: &Source) -> Result<Refreshed, String> {
        let root = self.root.clone();
        // An unusable cache is fetched again in full and replaced; the start's
        // notices name what was wrong with it.
        let cached = tokio::task::spawn_blocking(move || Cached::read(&root))
            .await
            .map_err(|_| "catalog cache reader stopped")?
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
        let answer = source
            .fetch(cached.as_ref().and_then(Cached::etag))
            .await
            .map_err(|error| error.to_string())?;
        let (catalog, changed) = tokio::task::spawn_blocking(move || {
            Ok::<_, String>(match answer {
                Answer::Unchanged => (
                    cached
                        .ok_or("models.dev confirmed a catalog this profile does not have")?
                        .confirmed(now),
                    false,
                ),
                Answer::Body { bytes, etag } => {
                    let fetched = Cached::fetched(&bytes, etag.as_deref(), now)
                        .map_err(|error| error.to_string())?;
                    let changed = cached.is_none_or(|cached| !cached.describes_same(&fetched));
                    (fetched, changed)
                }
            })
        })
        .await
        .map_err(|_| "catalog reader stopped")??;
        // Serialized with connection changes, which republish the same way.
        let permit = Arc::clone(&self.operations)
            .acquire_owned()
            .await
            .map_err(|_| "connection owner stopped")?;
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            catalog
                .write(&owner.root)
                .map_err(|error| error.to_string())?;
            if !changed {
                return Ok(Refreshed::Confirmed);
            }
            let republished = owner.republish()?;
            Ok(Refreshed::Replaced { republished })
        })
        .await
        .map_err(|_| "catalog cache writer stopped")?
    }

    /// Publish a generation built from the current connections and catalog;
    /// whether there was one to publish.
    pub(super) fn republish(&self) -> Result<bool, String> {
        let Some(application) = self.application() else {
            return Ok(false);
        };
        let records = match Store::read_snapshot(&self.root).map_err(|error| error.to_string())? {
            Some(records) if !records.connections.is_empty() => records,
            _ => return Ok(false),
        };
        match self
            .prepare_generation(&records)
            .map_err(|error| error.to_string())?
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
