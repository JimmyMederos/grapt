//! Pure folds of the native work we can prove has settled. Unsupported event
//! shapes remain retention evidence; a terminal execution alone is not proof.
use crate::cleanup::{EvidenceError, PermissionEvidence};
use std::collections::BTreeMap;

use crate::inbox::{InboxEvent, InboxFold};
use crate::{HistoryRow, MessageHistory, StepTerminal};
use grapt_store::event::{request_cache, EventKind};
use grapt_store::form::FormEvent;
use grapt_types::{
    BlockerState, CancelledBy, ExternalEffectState, FormAnswer, FormBlockerState, FormId,
    SessionId, StepTerminalReason,
};
use serde::Deserialize;
use serde_json::Value;

use super::tools;

#[derive(Default)]
pub(super) struct WorkEvidence<P: PermissionEvidence> {
    inbox_fold: InboxFold,
    permissions: P,
    history: MessageHistory,
    tools: tools::Tools,
    forms: BTreeMap<FormId, FormBlockerState>,
    last_work: Option<u64>,
    execution_terminal: Option<u64>,
    ambiguous: bool,
    /// Whether the newest owner status, unless an execution terminal
    /// followed it, still reads running or waiting.
    status_active: bool,
    pub(super) observed_ms: i64,
}

impl<P: PermissionEvidence> WorkEvidence<P> {
    pub(super) fn execution_settled(&mut self, seq: u64) {
        self.execution_terminal = Some(seq);
        // A terminal supersedes the owner status its execution started with.
        self.status_active = false;
    }

    /// False means the event is not understood well enough to permit cleanup.
    pub(super) fn observe(
        &mut self,
        session: &SessionId,
        seq: u64,
        raw_kind: &str,
        data: &Value,
    ) -> Result<bool, EvidenceError> {
        let Ok(kind) = EventKind::parse(raw_kind) else {
            return Ok(false);
        };
        let name = kind.name();
        let version = kind.version().value();
        if data
            .get("sessionID")
            .is_some_and(|value| value.as_str() != Some(session.as_str()))
        {
            return Err(EvidenceError::IdentityMismatch("work payload"));
        }
        match kind {
            EventKind::SessionInputAdmittedV1 | EventKind::SessionInputPromotedV1 => {
                let event = InboxEvent::decode(name, version, data)
                    .map_err(EvidenceError::decoded)?
                    .ok_or(EvidenceError::Missing("inbox fact"))?;
                // Agent/operation mail has a separate capture/ack lifecycle; the
                // pending-input fold deliberately does not settle that lifecycle.
                if !matches!(
                    event,
                    InboxEvent::Admitted { .. }
                        | InboxEvent::SyntheticAdmitted { .. }
                        | InboxEvent::Promoted { .. }
                ) {
                    return Ok(false);
                }
                self.inbox_fold.apply(event, seq);
            }
            EventKind::PermissionAskedV1
            | EventKind::PermissionAskedV2
            | EventKind::PermissionRepliedV1
            | EventKind::PermissionRepliedV2
            | EventKind::PermissionSuspendedV1
            | EventKind::PermissionCancelledV1 => {
                self.permissions.observe(name, version, data)?;
            }
            EventKind::FormCreatedV1
            | EventKind::FormSuspendedV1
            | EventKind::FormRepliedV1
            | EventKind::FormCancelledV1 => {
                self.form(
                    FormEvent::decode(name, version, data)
                        .map_err(EvidenceError::decoded)?
                        .ok_or(EvidenceError::Missing("form fact"))?,
                )?;
            }
            EventKind::SessionAssistantMessageOpenedV1
            | EventKind::SessionAssistantMessageOpenedV2
            | EventKind::SessionContentBlockOpenedV1
            | EventKind::SessionContentAppendedV1
            | EventKind::SessionUsageObservedV1
            | EventKind::SessionUsageObservedV2
            | EventKind::SessionStepEndedV2
            | EventKind::SessionStepEndedV3
            | EventKind::SessionStepFailedV2
            | EventKind::SessionStepFailedV3 => {
                self.observe_message(kind, seq, data)?;
            }
            EventKind::SessionToolInputStartedV1
            | EventKind::SessionToolInputStartedV2
            | EventKind::SessionToolCallProjectedV1
            | EventKind::SessionToolNestedStartedV1
            | EventKind::SessionToolTerminalV1 => {
                self.tools.observe(session, kind, data)?;
                self.history
                    .apply(HistoryRow {
                        seq,
                        kind_name: name,
                        kind_version: version,
                        data,
                    })
                    .map_err(EvidenceError::decoded)?;
            }
            EventKind::SessionRequestCacheV1 | EventKind::SessionRequestCacheV2 => {
                request_cache::decode_versioned(version, data).map_err(EvidenceError::decoded)?;
            }
            EventKind::SessionRequestContextV1 => {
                grapt_store::event::request_context::decode(data)
                    .map_err(EvidenceError::decoded)?;
            }
            // A read that kept a prompt cached is no work of its own.
            EventKind::SessionCacheRefreshStartedV1 | EventKind::SessionCacheRefreshEndedV1 => {
                validate_cache_refresh(kind, data)?;
                return Ok(true);
            }
            // Every execution journals its owner's status. It is operational
            // evidence, not work: it settles only by its newest state.
            EventKind::SessionStatusStartedV1 | EventKind::SessionStatusChangedV1 => {
                let Ok(status) = serde_json::from_value::<OwnerStatus>(data.clone()) else {
                    return Ok(false);
                };
                if status.session != session.as_str() || status.execution.is_empty() {
                    return Err(EvidenceError::IdentityMismatch("session status"));
                }
                self.status_active = status.state.active();
                return Ok(true);
            }
            EventKind::SessionConfigBoundV1 | EventKind::SessionInstructionsUpdatedV2 => {
                validate_session_context(kind, session, data)?;
                return Ok(true);
            }
            // Legacy histories, compaction/revert/fork, native mail and future
            // versions have additional settlement/lineage semantics: retain.
            _ => return Ok(false),
        }
        self.last_work = Some(seq);
        Ok(true)
    }

    fn observe_message(
        &mut self,
        kind: EventKind,
        seq: u64,
        data: &Value,
    ) -> Result<(), EvidenceError> {
        self.history
            .apply(HistoryRow {
                seq,
                kind_name: kind.name(),
                kind_version: kind.version().value(),
                data,
            })
            .map_err(EvidenceError::decoded)?;
        self.tools.message(kind, data)?;
        if kind == EventKind::SessionContentAppendedV1 {
            self.tools.content(data)?;
        }
        // Check failed terminals even when an opening is missing: the
        // history fold can legitimately read terminals without messages.
        let reason = match kind {
            EventKind::SessionStepFailedV2 => Some(
                grapt_store::event::session_step_failed::decode(data)
                    .map_err(EvidenceError::decoded)?
                    .reason()
                    .clone(),
            ),
            EventKind::SessionStepFailedV3 => {
                let observed = grapt_store::event::session_step_observed::decode_failed(data)
                    .map_err(EvidenceError::decoded)?;
                self.observed_ms = self.observed_ms.max(observed.completed_at().as_millis());
                Some(observed.fact().reason().clone())
            }
            EventKind::SessionStepEndedV3 => {
                let observed = grapt_store::event::session_step_observed::decode_ended(data)
                    .map_err(EvidenceError::decoded)?;
                self.observed_ms = self.observed_ms.max(observed.completed_at().as_millis());
                None
            }
            _ => None,
        };
        self.ambiguous |= reason.as_ref().is_some_and(uncertain);
        Ok(())
    }

    pub(super) fn unresolved(&self) -> Result<bool, EvidenceError> {
        if !self.inbox_fold.violations.is_empty()
            || !self.inbox_fold.unmatched_promotions.is_empty()
            || self.history.orphaned_items() != 0
        {
            return Err(EvidenceError::IncompleteOrContradictoryWorkHistory);
        }
        let permission_unresolved = self.permissions.unresolved()?;
        let messages = self.history.messages().map_err(EvidenceError::decoded)?;
        Ok(self.ambiguous
            || self.status_active
            || self.tools.unresolved()
            || !self.inbox_fold.pending.is_empty()
            || self.forms.values().any(|state| !state.is_terminal())
            || permission_unresolved
            || self
                .last_work
                .is_some_and(|seq| self.execution_terminal.is_none_or(|end| end < seq))
            || messages.iter().any(|message| match &message.terminal {
                None => true,
                Some(StepTerminal::Failed { reason }) => uncertain(reason),
                Some(StepTerminal::Ended { .. }) => false,
            }))
    }

    fn form(&mut self, event: FormEvent) -> Result<(), EvidenceError> {
        match event {
            FormEvent::Created { id, .. } => {
                if self.forms.insert(id, BlockerState::Issued).is_some() {
                    return Err(EvidenceError::Duplicate("form admission"));
                }
            }
            FormEvent::Suspended { form, reason, .. } => {
                let state = self.forms.get_mut(&form).ok_or(EvidenceError::Without {
                    what: "form suspension",
                    predecessor: "admission",
                })?;
                if !matches!(state, BlockerState::Issued) {
                    return Err(EvidenceError::Without {
                        what: "form suspension",
                        predecessor: "pending form",
                    });
                }
                *state = BlockerState::Suspended(reason);
            }
            FormEvent::Answered { form, answer, .. } => {
                let answer = FormAnswer::new(grapt_store::event::canonical_string(&answer))
                    .ok_or(EvidenceError::Invalid("form answer"))?;
                self.settle_form(form, BlockerState::Settled(answer))?;
            }
            FormEvent::Cancelled { form, .. } => {
                self.settle_form(form, BlockerState::Cancelled(CancelledBy::User))?;
            }
        }
        Ok(())
    }

    fn settle_form(
        &mut self,
        form: FormId,
        terminal: FormBlockerState,
    ) -> Result<(), EvidenceError> {
        let state = self.forms.get_mut(&form).ok_or(EvidenceError::Without {
            what: "form terminal",
            predecessor: "admission",
        })?;
        if state.is_terminal() {
            return Err(EvidenceError::Duplicate("form terminal"));
        }
        *state = terminal;
        Ok(())
    }
}

fn validate_session_context(
    kind: EventKind,
    session: &SessionId,
    data: &Value,
) -> Result<(), EvidenceError> {
    if kind == EventKind::SessionConfigBoundV1 {
        let binding: Binding =
            serde_json::from_value(data.clone()).map_err(EvidenceError::decoded)?;
        let bound: SessionId = binding
            .session
            .parse()
            .map_err(EvidenceError::identity("config session"))?;
        if bound != *session {
            return Err(EvidenceError::ConfigBindingIdentityMismatch);
        }
    } else {
        if data.as_object().is_none_or(|object| object.len() != 2)
            || data.get("sessionID").and_then(Value::as_str) != Some(session.as_str())
        {
            return Err(EvidenceError::Malformed("instruction delta envelope"));
        }
        crate::instruction::InstructionFold::default()
            .apply(
                session.clone(),
                data.get("delta")
                    .ok_or(EvidenceError::Missing("instruction delta"))?,
            )
            .map_err(EvidenceError::decoded)?;
    }
    Ok(())
}

fn validate_cache_refresh(kind: EventKind, data: &Value) -> Result<(), EvidenceError> {
    use grapt_store::event::cache_refresh;
    if kind == EventKind::SessionCacheRefreshStartedV1 {
        cache_refresh::decode_started(data).map(drop)
    } else {
        cache_refresh::decode_ended(data).map(drop)
    }
    .map_err(EvidenceError::decoded)
}

fn uncertain(reason: &StepTerminalReason) -> bool {
    matches!(
        reason,
        StepTerminalReason::Unknown { .. }
            | StepTerminalReason::DurabilityFailure
            | StepTerminalReason::ProcessLoss {
                effect: ExternalEffectState::Ambiguous { .. }
            }
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerStatus {
    #[serde(rename = "sessionID")]
    session: String,
    #[serde(rename = "executionID")]
    execution: String,
    state: crate::service_state::State,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    #[serde(rename = "sessionID")]
    session: String,
    // Deserialize through the owner, without reading its selected file.
    #[serde(rename = "binding")]
    _binding: crate::config_binding::ConfigBinding,
}
