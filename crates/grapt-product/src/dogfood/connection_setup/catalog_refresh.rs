//! Keep the profile's copy of the public model catalog current. A started
//! service fetches it once in the background, conditionally on the cached
//! copy's validator, and republishes its provider generation when the catalog
//! changed. Startup never waits on the network, and a failed fetch keeps what
//! was there.
use super::install::Prepared;
use super::*;
use grapt_connections::catalog::refresh::{Cached, BYTE_CAP, SOURCE};

/// How long a fetched catalog counts as current before a start fetches again.
const FRESH_FOR_MS: i64 = 60 * 60 * 1000;
/// Set to any value to keep a service from fetching the public catalog.
pub(crate) const DISABLE_VARIABLE: &str = "GRAPT_DISABLE_MODELS_FETCH";

/// What the source answered: the cached catalog still holds, or a new body.
enum Answer {
    Unchanged,
    Body {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

impl ConnectionSetup {
    /// Begin one background refresh on `runtime`, unless it is switched off.
    /// Test builds never reach the public network.
    pub(crate) fn start_catalog_refresh(self: &Arc<Self>, runtime: &tokio::runtime::Handle) {
        if cfg!(feature = "loopback-provider-testkit")
            || !self.activate
            || std::env::var_os(DISABLE_VARIABLE).is_some()
        {
            return;
        }
        let owner = Arc::clone(self);
        runtime.spawn(async move {
            if let Err(reason) = owner.refresh_catalog().await {
                crate::diagnostics::report(format!("model catalog refresh skipped: {reason}"));
            }
        });
    }

    async fn refresh_catalog(&self) -> Result<(), String> {
        let root = self.root.clone();
        let cached = tokio::task::spawn_blocking(move || Cached::read(&root))
            .await
            .map_err(|_| "catalog cache reader stopped")?
            // An unusable cache is fetched again in full and replaced.
            .unwrap_or_else(|reason| {
                crate::diagnostics::report(format!("replacing the model catalog cache: {reason}"));
                None
            });
        let now = grapt_store::SystemClock.now().as_millis();
        let current = |cached: &Cached| {
            let age = now.saturating_sub(cached.fetched_ms());
            (0..FRESH_FOR_MS).contains(&age)
        };
        if cached.as_ref().is_some_and(current) {
            return Ok(());
        }
        let answer = fetch(cached.as_ref().and_then(Cached::etag)).await?;
        let (catalog, changed) = tokio::task::spawn_blocking(move || {
            Ok::<_, String>(match answer {
                Answer::Unchanged => (
                    cached
                        .ok_or("models.dev confirmed a catalog this profile does not have")?
                        .confirmed(now),
                    false,
                ),
                Answer::Body { bytes, etag } => {
                    let fetched = Cached::fetched(&bytes, etag.as_deref(), now)?;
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
            catalog.write(&owner.root)?;
            if changed {
                owner.republish()?;
            }
            Ok(())
        })
        .await
        .map_err(|_| "catalog cache writer stopped")?
    }

    /// Publish a generation built from the current connections and catalog.
    fn republish(&self) -> Result<(), String> {
        let Some(application) = self.application() else {
            return Ok(());
        };
        let records = match Store::read_snapshot(&self.root).map_err(|error| error.to_string())? {
            Some(records) if !records.connections.is_empty() => records,
            _ => return Ok(()),
        };
        match self
            .prepare_generation(&records)
            .map_err(|error| error.to_string())?
        {
            Prepared::Update(_, generation) => application.providers.publish(generation),
            Prepared::Pending | Prepared::First(..) => (),
        }
        Ok(())
    }
}

/// Ask the source for its catalog, conditionally on `etag`.
async fn fetch(etag: Option<&str>) -> Result<Answer, String> {
    let client = grapt_login::chatgpt::production_client().map_err(|error| error.to_string())?;
    let mut request = client
        .get(SOURCE)
        .header("user-agent", concat!("grapt/", env!("CARGO_PKG_VERSION")));
    if let Some(tag) = etag {
        request = request.header("if-none-match", tag);
    }
    let mut response = request
        .send()
        .await
        .map_err(|_| "models.dev could not be reached")?;
    match response.status().as_u16() {
        304 => return Ok(Answer::Unchanged),
        200 => (),
        status => return Err(format!("models.dev answered HTTP {status}")),
    }
    let etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "models.dev stopped answering")?
    {
        if chunk.len() > BYTE_CAP.saturating_sub(bytes.len()) {
            return Err("models.dev catalog exceeds its byte bound".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Answer::Body { bytes, etag })
}
