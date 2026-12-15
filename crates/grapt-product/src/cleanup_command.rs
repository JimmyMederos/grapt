//! Offline cleanup command dispatch, separate from provider/service startup.
use crate::session_cleanup::{CleanupCommand, CleanupDisposition};
use grapt_store::{OsRandomIds, SystemClock};

#[derive(Debug, thiserror::Error)]
pub(crate) enum CleanupCommandError {
    #[error("{0}")]
    Cleanup(#[from] crate::session_cleanup::CleanupError),
    #[error("{0}")]
    Config(#[from] grapt_platform::ConfigPublicationError),
    #[error("{0}")]
    Ids(#[from] grapt_store::InstanceSeedError),
    #[error("{0}")]
    Encode(#[from] serde_json::Error),
}

pub(crate) fn run(arguments: &[String]) -> Result<String, CleanupCommandError> {
    let command = CleanupCommand::parse(arguments)?;
    let config = grapt_platform::PublishedConfig::load(command.service())?;
    let ids = OsRandomIds::seed()?;
    let report = command.run(config.build().as_str(), &SystemClock, &ids)?;
    let rows = report
        .sessions
        .iter()
        .map(|row| {
            let (disposition, reason) = match &row.disposition {
                CleanupDisposition::Eligible => ("eligible", None),
                CleanupDisposition::Tombstoned => ("tombstoned", None),
                CleanupDisposition::Retained(reason) => ("retained", Some(format!("{reason:?}"))),
            };
            serde_json::json!({
                "session":row.session.as_str(), "last_event_ms":row.last_event_ms,
                "disposition":disposition, "reason":reason,
            })
        })
        .collect::<Vec<_>>();
    Ok(serde_json::to_string(&serde_json::json!({
        "schema":"grapt.session-retention.v1", "applied":report.applied,
        "physical_erasure":false, "sessions":rows,
    }))?)
}

pub(crate) const HELP: &str = "usage: grapt-server cleanup-sessions --service <absolute-profile> --cutoff <unix-ms> --current-session <ses_id> [--apply]\n\nOffline session-retention cleanup. Stop the service first; a live owner refuses.\nDry-run is the default; --apply appends session tombstones. Both modes take the\nregistration lock. The cutoff must be in the past. Current, recent, active,\npending-effect, descendant-bearing or uncertain sessions are retained.\nThis is not physical erasure: events, artifacts and operational evidence remain.\nSee docs/session-cleanup.md for exclusions and coordination limits.";
