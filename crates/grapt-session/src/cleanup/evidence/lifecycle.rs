use crate::cleanup::{EvidenceError, PermissionEvidence, RetentionReason};
use std::collections::BTreeSet;

use crate::{SessionEvent, SessionSeed};
use grapt_types::{ExecutionId, ProjectId, SessionId, WorkspaceId};
use serde::Deserialize;
use serde_json::Value;

use super::work::WorkEvidence;

#[derive(Default)]
pub(crate) struct SessionEvidence<P: PermissionEvidence> {
    pub(super) seq: Option<u64>,
    pub(super) last_event_ms: i64,
    pub(super) seeded: bool,
    pub(super) deleted: bool,
    pub(super) parent: Option<SessionId>,
    pub(super) retained: Option<RetentionReason>,
    pub(super) open_execution: Option<ExecutionId>,
    executions: BTreeSet<ExecutionId>,
    work: WorkEvidence<P>,
    unfamiliar_work: bool,
}

impl<P: PermissionEvidence> SessionEvidence<P> {
    pub(crate) fn retain(&mut self, reason: RetentionReason) {
        let _ = self.retained.get_or_insert(reason);
    }

    pub(super) fn finish(&mut self) -> Result<(), EvidenceError> {
        // Partial folds cannot certify unfamiliar histories. They also must not
        // turn an already-retained mail/legacy session into a service-wide error.
        if !self.deleted && !self.unfamiliar_work && self.work.unresolved()? {
            self.retain(RetentionReason::UnresolvedWork);
        }
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        session: &SessionId,
        position: (u64, i64),
        kind: &str,
        raw: Option<String>,
        cutoff: i64,
    ) -> Result<(), EvidenceError> {
        let (seq, created) = position;
        let tombstone = matches!(kind, "session.deleted.1" | "session.deleted.2");
        // Deleting a Session erases everything before its tombstone.
        let follows = match self.seq {
            Some(last) => last.checked_add(1) == Some(seq),
            None => seq == 0 || tombstone,
        };
        if created < 0 || !follows {
            return Err(EvidenceError::NegativeTimestampOrNoncontiguousSequence);
        }
        self.seq = Some(seq);
        self.last_event_ms = self.last_event_ms.max(created);
        let data: Value =
            serde_json::from_str(&super::required(raw)?).map_err(EvidenceError::SessionJson)?;
        if self.deleted {
            return Err(EvidenceError::ActivityAfterTombstone);
        }
        if tombstone {
            self.deleted = true;
            return Ok(());
        }
        if kind.starts_with("session.created.") && kind != "session.created.1" {
            // A future seed might describe lineage differently. It can protect
            // any candidate, so refusing only this aggregate would not suffice.
            return Err(EvidenceError::Unfamiliar {
                what: "seed version",
                prevents: "complete lineage inspection",
            });
        }
        let understood = matches!(
            kind,
            "session.created.1"
                | "session.renamed.1"
                | "session.agent.selected.1"
                | "session.model.selected.1"
                | "session.preset.selected.1"
                | "session.launched.1"
                | "session.prompt-cache.pinned.1"
                | "session.execution.started.1"
                | "session.execution.succeeded.1"
                | "session.execution.failed.1"
                | "session.execution.interrupted.1"
        );
        if !understood {
            if !self.seeded {
                return Err(EvidenceError::HasNo {
                    what: "session work",
                    owner: "seed",
                });
            }
            if kind == "session.status.changed.1" {
                self.close_process_loss_execution(session, &data);
            }
            if !self.work.observe(session, seq, kind, &data)? {
                self.unfamiliar_work = true;
                self.retain(RetentionReason::UnfamiliarOrWorkEvidence);
            }
            // v3 terminals reserve their event timestamp before provider I/O;
            // their explicit completion observation can be substantially later.
            self.last_event_ms = self.last_event_ms.max(self.work.observed_ms);
            return Ok(());
        }
        if data.get("sessionID").and_then(Value::as_str) != Some(session.as_str()) {
            return Err(EvidenceError::IdentityMismatch("session payload"));
        }
        if kind.starts_with("session.execution.") {
            return self.execution(session, kind, data);
        }
        let name = kind
            .strip_suffix(".1")
            .ok_or(EvidenceError::Unsupported("lifecycle version"))?;
        let event = SessionEvent::decode(name, 1, &data)
            .map_err(EvidenceError::decoded)?
            .ok_or(EvidenceError::Unsupported("lifecycle event"))?;
        if let SessionEvent::Created { info, .. } = event {
            if self.seeded || seq != 0 {
                return Err(EvidenceError::DuplicateOrMisplacedSeed);
            }
            self.parent = parent(&info)?;
            validate_seed(session, &info)?;
            for field in ["created", "updated"] {
                let stamp = info
                    .get("time")
                    .and_then(|time| time.get(field))
                    .and_then(Value::as_i64)
                    .filter(|stamp| *stamp >= 0)
                    .ok_or(EvidenceError::MissingOrInvalidSeedTimestamp)?;
                if stamp >= cutoff {
                    self.retain(RetentionReason::NotOld);
                }
            }
            self.seeded = true;
            if self.parent.is_some() {
                self.retain(RetentionReason::Family);
            }
        } else if !self.seeded {
            return Err(EvidenceError::HasNo {
                what: "session lifecycle update",
                owner: "seed",
            });
        }
        Ok(())
    }

    fn execution(
        &mut self,
        session: &SessionId,
        kind: &str,
        data: Value,
    ) -> Result<(), EvidenceError> {
        let data: ExecutionData = serde_json::from_value(data).map_err(EvidenceError::decoded)?;
        let execution =
            ExecutionId::new(data.execution).ok_or(EvidenceError::EmptyIdentity("execution"))?;
        if !self.seeded || data.session != session.as_str() {
            return Err(EvidenceError::HasNo {
                what: "execution",
                owner: "matching session seed",
            });
        }
        let failed = kind == "session.execution.failed.1";
        let interrupted = kind == "session.execution.interrupted.1";
        if data.error.is_some() != failed
            || data.reason.is_some() != interrupted
            || data.error.as_ref().is_some_and(|failure| {
                failure.name.is_empty() || failure.message.is_empty() || failure.message.len() > 512
            })
            || data
                .reason
                .as_deref()
                .is_some_and(|reason| !matches!(reason, "user" | "shutdown" | "superseded"))
        {
            return Err(EvidenceError::Malformed("execution terminal payload"));
        }
        if kind == "session.execution.started.1" {
            if self.open_execution.is_some() || !self.executions.insert(execution.clone()) {
                return Err(EvidenceError::OverlappingOrDuplicateExecutionStart);
            }
            self.open_execution = Some(execution);
        } else if self.open_execution.as_ref() != Some(&execution) {
            return Err(EvidenceError::HasNo {
                what: "execution terminal",
                owner: "matching open execution",
            });
        } else {
            self.open_execution = None;
            self.work
                .execution_settled(self.seq.ok_or(EvidenceError::HasNo {
                    what: "execution",
                    owner: "sequence",
                })?);
        }
        Ok(())
    }

    /// Startup recovery records `session.status.changed.1` with
    /// `disconnected/process-loss` for an execution cut by process loss rather
    /// than inventing an execution terminal. Clear `open_execution` when the
    /// matching recovery record appears so a successor execution (auto-resume
    /// or follow-up prompt) is not refused as an overlapping start.
    fn close_process_loss_execution(&mut self, session: &SessionId, data: &Value) {
        let Some(open) = self.open_execution.as_ref() else {
            return;
        };
        let matches_session =
            data.get("sessionID").and_then(Value::as_str) == Some(session.as_str());
        let matches_execution =
            data.get("executionID").and_then(Value::as_str) == Some(open.as_str());
        let is_process_loss_disconnect = data.pointer("/state/type").and_then(Value::as_str)
            == Some("disconnected")
            && data.pointer("/state/reason").and_then(Value::as_str) == Some("process-loss");
        if matches_session && matches_execution && is_process_loss_disconnect {
            self.open_execution = None;
            // Recovery closes the execution without a terminal: what its
            // effects did before the loss is unknown, so the session stays.
            self.retain(RetentionReason::IncompleteExecution);
        }
    }
}

fn parent(info: &Value) -> Result<Option<SessionId>, EvidenceError> {
    info.get("parentID")
        .map(|raw| {
            raw.as_str()
                .ok_or(EvidenceError::Invalid("session parent identity"))?
                .parse()
                .map_err(EvidenceError::identity("session parent"))
        })
        .transpose()
}

fn validate_seed(session: &SessionId, info: &Value) -> Result<(), EvidenceError> {
    let string = |field| {
        info.get(field)
            .and_then(Value::as_str)
            .ok_or(EvidenceError::Missing("seed field"))
    };
    if string("id")? != session.as_str() {
        return Err(EvidenceError::SeedIdentityMismatch);
    }
    let project =
        ProjectId::new(string("projectID")?).ok_or(EvidenceError::Invalid("seed project"))?;
    let mut seed = SessionSeed::new(project, string("directory")?, string("title")?)
        .map_err(EvidenceError::decoded)?;
    if let Some(workspace) = info.get("workspaceID") {
        let workspace = WorkspaceId::new(
            workspace
                .as_str()
                .ok_or(EvidenceError::Invalid("workspace"))?,
        )
        .ok_or(EvidenceError::EmptyIdentity("workspace"))?;
        seed = seed
            .with_workspace(workspace)
            .map_err(EvidenceError::decoded)?;
    }
    if let Some(slug) = info.get("slug") {
        seed = seed
            .with_slug(slug.as_str().ok_or(EvidenceError::Invalid("slug"))?)
            .map_err(EvidenceError::decoded)?;
    }
    if let Some(agent) = info.get("agent") {
        seed = seed
            .with_agent(agent.as_str().ok_or(EvidenceError::Invalid("agent"))?)
            .map_err(EvidenceError::decoded)?;
    }
    if let Some(model) = info.get("model") {
        seed.with_model(model.clone())
            .map_err(EvidenceError::decoded)?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionData {
    #[serde(rename = "sessionID")]
    session: String,
    #[serde(rename = "executionID")]
    execution: String,
    error: Option<ExecutionFailure>,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionFailure {
    #[serde(rename = "type")]
    name: String,
    message: String,
}
