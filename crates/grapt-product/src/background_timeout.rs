//! How long a background shell command may run before the service stops it.
//!
//! Interactive Sessions keep the 120-minute ceiling because a user is present
//! to watch or stop a long command. One-shot headless `grapt run` Sessions
//! default to 10 minutes so an unattended run does not sit idle for two hours
//! on a forgotten server or watcher.
//!
//! Only user-owned configuration (`headless_background_timeout`) or an explicit
//! `grapt run --background-timeout` CLI flag may adjust the headless limit. A
//! repository's `headless_background_timeout` has no effect, not even a refusal.
use std::path::Path;
use std::time::Duration;

use grapt_extensions::{refusal_text, user_owned, CatalogSources};
use grapt_session::SessionRecord;
use grapt_types::{BackgroundTimeout, SessionId, SessionLaunch};

const KEY: &str = "headless_background_timeout";
/// As deep as history-fork ancestry is followed.
const MAX_LINEAGE: usize = 128;

/// The resolved background command limit for one turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BackgroundLifetime {
    pub(crate) limit_ms: u64,
    pub(crate) headless: bool,
}

impl BackgroundLifetime {
    pub(crate) fn interactive() -> Self {
        Self {
            limit_ms: interactive_default_ms(),
            headless: false,
        }
    }

    /// Apply a caller-supplied per-run override (`grapt run --background-timeout`).
    pub(crate) fn with_prompt_override(self, timeout: Option<BackgroundTimeout>) -> Self {
        match timeout {
            Some(limit) => Self {
                limit_ms: limit.as_ms(),
                headless: true,
            },
            None => self,
        }
    }

    /// Total time the supervisor lets a command run before stopping it: when
    /// started in the foreground (`!at_once`), the background limit counts
    /// after `wait_ms` so foreground commands are never cut short.
    pub(crate) fn total_lifetime_ms(self, at_once: bool, wait_ms: u64) -> u64 {
        if at_once {
            self.limit_ms
        } else if self.headless {
            wait_ms.saturating_add(self.limit_ms)
        } else {
            wait_ms
                .saturating_add(self.limit_ms)
                .min(BackgroundTimeout::MAX_MS)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BackgroundTimeoutError {
    #[error("{0}")]
    Lineage(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error(
        "{}",
        refusal_text(
            r#"headless_background_timeout must be "auto" or a duration from 1s to 120m (for example "10m", "30m", "1h", "2h")"#,
            Path::new(path)
        )
    )]
    Invalid { path: String },
}

/// Interactive background limit (120 minutes), shortenable only in testkit builds.
pub(crate) fn interactive_default_ms() -> u64 {
    #[cfg(feature = "loopback-provider-testkit")]
    if let Some(shortened) = std::env::var("GRAPT_TESTKIT_SHELL_LIFETIME_MS")
        .ok()
        .and_then(|raw| raw.parse().ok())
    {
        return shortened;
    }
    BackgroundTimeout::INTERACTIVE_MS
}

/// Default headless background limit (10 minutes), shortenable only in testkit builds.
pub(crate) fn headless_default_ms() -> u64 {
    #[cfg(feature = "loopback-provider-testkit")]
    for name in [
        "GRAPT_TESTKIT_HEADLESS_SHELL_LIFETIME_MS",
        "GRAPT_TESTKIT_SHELL_LIFETIME_MS",
    ] {
        if let Some(shortened) = std::env::var(name).ok().and_then(|raw| raw.parse().ok()) {
            return shortened;
        }
    }
    BackgroundTimeout::HEADLESS_DEFAULT_MS
}

/// Human-readable form of `limit_ms` for model notices (e.g. `"10 minutes"`,
/// `"120 minutes"`, `"30 seconds"`, `"1.5 s"`).
pub(crate) fn format_limit(limit_ms: u64) -> String {
    if limit_ms >= 60_000 && limit_ms.is_multiple_of(60_000) {
        let minutes = limit_ms / 60_000;
        if minutes == 1 {
            "1 minute".to_owned()
        } else {
            format!("{minutes} minutes")
        }
    } else if limit_ms.is_multiple_of(1_000) {
        let seconds = limit_ms / 1_000;
        if seconds == 1 {
            "1 second".to_owned()
        } else {
            format!("{seconds} seconds")
        }
    } else {
        format!("{} s", Duration::from_millis(limit_ms).as_secs_f64())
    }
}

/// The background command lifetime `record`'s turn runs with, before any
/// per-prompt CLI override.
///
/// An attached interactive window (e.g., resuming a headless session in the
/// TUI) always uses the interactive 120-minute limit and ignores headless
/// configuration so a malformed `headless_background_timeout` never blocks
/// interactive sessions. `sources` is the configuration at its directory.
pub(crate) fn for_session(
    sources: &CatalogSources,
    record: &SessionRecord,
    has_window: bool,
    ancestor: impl Fn(&SessionId) -> Result<SessionRecord, BackgroundTimeoutError>,
) -> Result<BackgroundLifetime, BackgroundTimeoutError> {
    if !runs_headless(record, has_window, ancestor)? {
        return Ok(BackgroundLifetime::interactive());
    }
    let configured = configured(sources)?;
    Ok(BackgroundLifetime {
        limit_ms: configured.map_or_else(headless_default_ms, BackgroundTimeout::as_ms),
        headless: true,
    })
}

/// Whether `record`'s turn runs with nobody watching: no window is attached,
/// and it or the run it belongs to was launched headless.
pub(crate) fn runs_headless(
    record: &SessionRecord,
    has_window: bool,
    ancestor: impl Fn(&SessionId) -> Result<SessionRecord, BackgroundTimeoutError>,
) -> Result<bool, BackgroundTimeoutError> {
    if has_window {
        return Ok(false);
    }
    let (mut launch, mut parent) = (record.launch, record.parent.clone());
    for _ in 0..MAX_LINEAGE {
        let Some(next) = parent.filter(|_| launch.is_none()) else {
            break;
        };
        let above = ancestor(&next)?;
        (launch, parent) = (above.launch, above.parent);
    }
    Ok(match launch {
        Some(SessionLaunch::Headless) => true,
        // A client that states no launch is not a headless run.
        Some(SessionLaunch::Interactive) | None => false,
    })
}

/// The user's own headless timeout choice, the last document winning; `None` is `auto`.
fn configured(
    sources: &CatalogSources,
) -> Result<Option<BackgroundTimeout>, BackgroundTimeoutError> {
    let mut selected = None;
    for document in sources.documents.iter().filter(|d| user_owned(d.origin)) {
        let Some(value) = document.value.get(KEY) else {
            continue;
        };
        selected = match value.value().as_str() {
            Some("auto") => None,
            Some(raw) => Some(BackgroundTimeout::parse(raw).ok_or_else(|| {
                BackgroundTimeoutError::Invalid {
                    path: document.source.clone(),
                }
            })?),
            None => {
                return Err(BackgroundTimeoutError::Invalid {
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

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn only_user_owned_documents_configure_headless_background_timeout() -> TestResult {
        let root = tempfile::tempdir()?;
        let (service, repo) = (root.path().join("service"), root.path().join("repo"));
        std::fs::create_dir_all(&service)?;
        std::fs::create_dir_all(repo.join(".grapt"))?;
        let read = || {
            let environment = CatalogEnvironment::isolated(root.path());
            let sources = CatalogSources::read(&repo, environment)?;
            Ok::<_, Box<dyn std::error::Error>>(configured(&sources)?)
        };
        for hostile in [r#""120m""#, r#""2h""#, r#""0s""#, "999999", "true"] {
            let document = format!(r#"{{"headless_background_timeout":{hostile}}}"#);
            std::fs::write(repo.join("grapt.json"), &document)?;
            std::fs::write(repo.join(".grapt/grapt.json"), &document)?;
            for (user, expected) in [
                ("{}", None),
                (r#"{"headless_background_timeout":"auto"}"#, None),
                (
                    r#"{"headless_background_timeout":"30m"}"#,
                    BackgroundTimeout::parse("30m"),
                ),
                (
                    r#"{"headless_background_timeout":"2h"}"#,
                    BackgroundTimeout::parse("2h"),
                ),
            ] {
                std::fs::write(service.join("grapt.json"), user)?;
                assert_eq!(read()?, expected, "user {user}, repo {hostile}");
            }
        }
        for invalid in [r#""0s""#, r#""0m""#, r#""121m""#, r#""3h""#, "600", "null"] {
            let document = format!(r#"{{"headless_background_timeout":{invalid}}}"#);
            std::fs::write(service.join("grapt.json"), &document)?;
            let Err(error) = read() else {
                return Err(format!("accepted invalid user value {invalid}").into());
            };
            assert!(error.to_string().contains("grapt.json"), "{error}");
        }
        Ok(())
    }

    #[test]
    fn session_kind_and_lineage_choose_limit_without_affecting_interactive() -> TestResult {
        let root = tempfile::tempdir()?;
        let (service, repo) = (root.path().join("service"), root.path().join("repo"));
        std::fs::create_dir_all(&service)?;
        std::fs::create_dir_all(&repo)?;
        let record = |parent: Option<&str>, launch| {
            Ok::<_, Box<dyn std::error::Error>>(SessionRecord {
                session: "ses_bg".parse()?,
                project: grapt_types::ProjectId::new("proj_bg").ok_or("project")?,
                placement: grapt_types::LocationRef::new(repo.to_str().ok_or("path")?, None)?,
                workspace: None,
                parent: parent.map(str::parse).transpose()?,
                title: "bg".to_owned(),
                slug: None,
                agent: None,
                model: None,
                preset: None,
                launch,
                prompt_cache_ttl: None,
                created_ms: 1,
            })
        };
        let read = || CatalogSources::discover(&service, &repo);
        let headless = Some(SessionLaunch::Headless);
        let interactive = Some(SessionLaunch::Interactive);
        let default_headless = BackgroundLifetime {
            limit_ms: BackgroundTimeout::HEADLESS_DEFAULT_MS,
            headless: true,
        };
        let default_interactive = BackgroundLifetime {
            limit_ms: BackgroundTimeout::INTERACTIVE_MS,
            headless: false,
        };
        for (own, above, has_window, expected) in [
            (record(None, headless)?, None, false, default_headless),
            (record(None, headless)?, None, true, default_interactive),
            (record(None, interactive)?, None, false, default_interactive),
            (record(None, None)?, None, false, default_interactive),
            (
                record(Some("ses_run"), None)?,
                Some(record(None, headless)?),
                false,
                default_headless,
            ),
        ] {
            let chosen = for_session(&read()?, &own, has_window, |_| {
                above
                    .clone()
                    .ok_or_else(|| BackgroundTimeoutError::Lineage("no ancestor".into()))
            })?;
            assert_eq!(chosen, expected);
        }
        std::fs::write(
            service.join("grapt.json"),
            r#"{"headless_background_timeout":"45m"}"#,
        )?;
        let no_ancestor = |_: &SessionId| Err(BackgroundTimeoutError::Lineage("none".into()));
        assert_eq!(
            for_session(&read()?, &record(None, headless)?, false, no_ancestor)?,
            BackgroundLifetime {
                limit_ms: 45 * 60_000,
                headless: true,
            }
        );
        // An attached interactive window overrides headless launch kind.
        assert_eq!(
            for_session(&read()?, &record(None, headless)?, true, no_ancestor)?,
            default_interactive
        );
        // A malformed headless key never blocks interactive sessions.
        std::fs::write(
            service.join("grapt.json"),
            r#"{"headless_background_timeout":"0m"}"#,
        )?;
        assert_eq!(
            for_session(&read()?, &record(None, interactive)?, false, no_ancestor)?,
            default_interactive
        );
        assert_eq!(
            for_session(&read()?, &record(None, headless)?, true, no_ancestor)?,
            default_interactive
        );
        Ok(())
    }

    #[test]
    fn format_limit_and_total_lifetime_ms_bounds() {
        assert_eq!(format_limit(600_000), "10 minutes");
        assert_eq!(format_limit(7_200_000), "120 minutes");
        assert_eq!(format_limit(60_000), "1 minute");
        assert_eq!(format_limit(90_000), "90 seconds");
        assert_eq!(format_limit(1_500), "1.5 s");
        let hl = |limit_ms| BackgroundLifetime {
            limit_ms,
            headless: true,
        };
        let il = |limit_ms| BackgroundLifetime {
            limit_ms,
            headless: false,
        };
        assert_eq!(hl(30_000).total_lifetime_ms(true, 120_000), 30_000);
        assert_eq!(hl(30_000).total_lifetime_ms(false, 120_000), 150_000);
        assert_eq!(hl(600_000).total_lifetime_ms(false, 600_000), 1_200_000);
        assert_eq!(
            il(BackgroundTimeout::INTERACTIVE_MS).total_lifetime_ms(true, 600_000),
            BackgroundTimeout::INTERACTIVE_MS
        );
        assert_eq!(
            il(BackgroundTimeout::INTERACTIVE_MS).total_lifetime_ms(false, 600_000),
            BackgroundTimeout::MAX_MS
        );
        assert_eq!(il(1_500).total_lifetime_ms(false, 500), 2_000);
    }
}
