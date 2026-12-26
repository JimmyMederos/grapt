//! How long a Session's conversation stays in Anthropic's prompt cache.
//!
//! A conversation someone returns to outlives the five-minute cache between
//! turns, so an interactive Session asks for an hour; a headless run rarely
//! pauses that long and takes the cheaper five-minute write. The first turn
//! pins the answer on the Session: see [`PromptCacheTtl`] for why it never
//! changes afterwards.
//!
//! The setting spends the user's money, so only the user's own configuration is
//! read. A repository's `prompt_cache_ttl` has no effect, not even a refusal.
use grapt_extensions::{refusal_text, user_owned, CatalogSources};
use grapt_session::SessionRecord;
use grapt_types::{PromptCacheTtl, SessionId, SessionLaunch};
use std::path::Path;

const KEY: &str = "prompt_cache_ttl";
/// As deep as history-fork ancestry is followed.
const MAX_LINEAGE: usize = 128;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PromptCacheTtlError {
    #[error("{0}")]
    Lineage(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error(
        "{}",
        refusal_text("prompt_cache_ttl must be \"auto\", \"5m\" or \"1h\"", Path::new(path))
    )]
    Invalid { path: String },
}

/// The lifetime `record`'s conversation runs with: the one it is pinned to,
/// else the one its nearest pinned ancestor runs with, so a subagent follows
/// the run it belongs to, else what the user configured for its kind of launch
/// in `sources`, the configuration at its directory.
pub(crate) fn for_session(
    sources: &CatalogSources,
    record: &SessionRecord,
    ancestor: impl Fn(&SessionId) -> Result<SessionRecord, PromptCacheTtlError>,
) -> Result<PromptCacheTtl, PromptCacheTtlError> {
    let (mut pinned, mut launch) = (record.prompt_cache_ttl, record.launch);
    let mut parent = record.parent.clone();
    for _ in 0..MAX_LINEAGE {
        let Some(next) = parent.filter(|_| pinned.is_none() && launch.is_none()) else {
            break;
        };
        let above = ancestor(&next)?;
        (pinned, launch, parent) = (above.prompt_cache_ttl, above.launch, above.parent);
    }
    if let Some(ttl) = pinned {
        return Ok(ttl);
    }
    Ok(configured(sources)?.unwrap_or(match launch {
        Some(SessionLaunch::Headless) => PromptCacheTtl::FiveMinutes,
        // A client that states no launch is not a headless run.
        Some(SessionLaunch::Interactive) | None => PromptCacheTtl::OneHour,
    }))
}

/// The user's own choice, the last document winning; `None` is `auto`.
fn configured(sources: &CatalogSources) -> Result<Option<PromptCacheTtl>, PromptCacheTtlError> {
    let mut selected = None;
    for document in sources.documents.iter().filter(|d| user_owned(d.origin)) {
        let Some(value) = document.value.get(KEY) else {
            continue;
        };
        selected = match value.value().as_str() {
            Some("auto") => None,
            Some(raw) if PromptCacheTtl::parse(raw).is_some() => PromptCacheTtl::parse(raw),
            _ => {
                return Err(PromptCacheTtlError::Invalid {
                    path: document.source.clone(),
                })
            }
        };
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_extensions::CatalogEnvironment;
    use PromptCacheTtl::{FiveMinutes, OneHour};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn only_the_users_own_documents_choose_a_lifetime() -> TestResult {
        let root = tempfile::tempdir()?;
        let (service, repo) = (root.path().join("service"), root.path().join("repo"));
        std::fs::create_dir_all(&service)?;
        std::fs::create_dir_all(repo.join(".grapt"))?;
        let read = || {
            let environment = CatalogEnvironment::isolated(root.path());
            let sources = CatalogSources::read(&repo, environment)?;
            Ok::<_, Box<dyn std::error::Error>>(configured(&sources)?)
        };
        // Neither a valid repository value nor a malformed one has any effect.
        for hostile in [r#""1h""#, r#""5m""#, r#""auto""#, "7"] {
            let document = format!(r#"{{"prompt_cache_ttl":{hostile}}}"#);
            std::fs::write(repo.join("grapt.json"), &document)?;
            std::fs::write(repo.join(".grapt/grapt.json"), &document)?;
            for (user, expected) in [
                ("{}", None),
                (r#"{"prompt_cache_ttl":"auto"}"#, None),
                (r#"{"prompt_cache_ttl":"5m"}"#, Some(FiveMinutes)),
                (r#"{"prompt_cache_ttl":"1h"}"#, Some(OneHour)),
            ] {
                std::fs::write(service.join("grapt.json"), user)?;
                assert_eq!(read()?, expected, "user {user}, repository {hostile}");
            }
        }
        for invalid in [r#""2h""#, "60", "null"] {
            let document = format!(r#"{{"prompt_cache_ttl":{invalid}}}"#);
            std::fs::write(service.join("grapt.json"), document)?;
            let refused = read().err().ok_or("an invalid lifetime was accepted")?;
            assert!(refused.to_string().contains("\"auto\", \"5m\" or \"1h\""));
        }
        Ok(())
    }

    /// Deleting the run a subagent belongs to does not change its lifetime.
    #[test]
    fn a_subagent_follows_its_run_after_the_run_is_deleted() -> TestResult {
        use grapt_session::{create_session, delete_session, SessionSeed, SessionStore};
        use grapt_store::{artifact::FilesystemArtifactStore, OsRandomIds, SystemClock};
        for pin in [None, Some(FiveMinutes)] {
            let root = tempfile::tempdir()?;
            let mut store =
                grapt_store::EventStore::open(&root.path().join("store.sqlite"), "ttl")?;
            let artifacts = FilesystemArtifactStore::open(
                root.path().join("artifacts"),
                b"k",
                Box::new(SystemClock),
            )?;
            let ids = OsRandomIds::seed()?;
            let authorities = grapt_types::DeterministicAuthorities::new(&SystemClock, &ids);
            let project = grapt_types::ProjectId::new("proj_ttl").ok_or("project")?;
            let seed = SessionSeed::new(project, root.path().to_str().ok_or("path")?, "run")?;
            // A pinned run states an interactive launch, so only its pin says 5m.
            let launch = match pin {
                None => SessionLaunch::Headless,
                Some(_) => SessionLaunch::Interactive,
            };
            let mut list = grapt_session::SessionListProjector;
            let launched = seed.clone().with_launch(launch);
            let run = create_session(&mut store, &authorities, &launched, &mut [&mut list])?;
            let run = run.session;
            if let Some(ttl) = pin {
                let aggregate = grapt_store::AggregateId::Session(run.clone());
                let pin = grapt_session::selection::pin_prompt_cache_ttl_within;
                store.elect_writer_with(&aggregate, |tx, writer| {
                    pin(tx, writer, &authorities, &run, ttl)
                })??;
            }
            let seed = seed.with_parent(run.clone());
            let child = create_session(&mut store, &authorities, &seed, &mut [&mut list])?;
            delete_session(
                &mut store,
                &artifacts,
                &authorities,
                &run,
                Default::default(),
            )?;

            let sessions = SessionStore::over(&store);
            let record = sessions.record(&child.session)?;
            let sources = CatalogSources::discover(root.path(), root.path())?;
            let chosen = for_session(&sources, &record, |id| {
                sessions
                    .ancestor(id)
                    .map_err(|error| PromptCacheTtlError::Lineage(error.into()))
            })?;
            assert_eq!(chosen, FiveMinutes, "run pinned {pin:?}");
        }
        Ok(())
    }

    #[test]
    fn a_session_follows_its_pin_then_its_family_then_its_launch() -> TestResult {
        let root = tempfile::tempdir()?;
        let record = |parent: Option<&str>, launch, prompt_cache_ttl| {
            Ok::<_, Box<dyn std::error::Error>>(SessionRecord {
                session: "ses_ttl".parse()?,
                project: grapt_types::ProjectId::new("proj_ttl").ok_or("project")?,
                placement: grapt_types::LocationRef::new(
                    root.path().to_str().ok_or("path")?,
                    None,
                )?,
                workspace: None,
                parent: parent.map(str::parse).transpose()?,
                title: "ttl".to_owned(),
                slug: None,
                agent: None,
                model: None,
                preset: None,
                launch,
                prompt_cache_ttl,
                created_ms: 1,
            })
        };
        let headless = Some(SessionLaunch::Headless);
        let interactive = Some(SessionLaunch::Interactive);
        for (own, above, expected) in [
            (record(None, headless, None)?, None, FiveMinutes),
            (record(None, interactive, None)?, None, OneHour),
            (record(None, None, None)?, None, OneHour),
            (record(None, headless, Some(OneHour))?, None, OneHour),
            // A subagent states no launch of its own.
            (
                record(Some("ses_run"), None, None)?,
                Some(record(None, headless, None)?),
                FiveMinutes,
            ),
            (
                record(Some("ses_run"), None, None)?,
                Some(record(None, None, Some(FiveMinutes))?),
                FiveMinutes,
            ),
        ] {
            let sources = CatalogSources::discover(root.path(), root.path())?;
            let chosen = for_session(&sources, &own, |_| {
                above
                    .clone()
                    .ok_or_else(|| PromptCacheTtlError::Lineage("no ancestor was named".into()))
            })?;
            assert_eq!(chosen, expected, "{own:?} under {above:?}");
        }
        Ok(())
    }
}
