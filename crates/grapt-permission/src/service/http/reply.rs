//! Permission reply settlement, cascade rejection, and session approval retention.
use super::*;

/// How much of a rejection's reason reaches the model, in JSON bytes.
const MAX_REJECTION_REASON_BYTES: usize = 1024;

/// A client's reason on one bounded line without control characters, or
/// none when nothing readable is left.
pub(super) fn rejection_reason(message: &str) -> Option<String> {
    let line = message
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!line.is_empty()).then(|| shorten(&line, MAX_REJECTION_REASON_BYTES))
}

impl PermissionHttpState {
    pub fn reply(
        &mut self,
        store: &mut EventStore,
        command: PermissionReplyCommand<'_>,
        mint_sibling: impl FnMut() -> Result<DecisionIds, PermissionHttpError>,
    ) -> Result<PermissionReplyEffect, PermissionHttpError> {
        self.reply_inner(store, command, mint_sibling, &[])
            .map(|(effect, _)| effect)
    }

    /// Notify exactly the live tool waiters whose replies committed together.
    /// The snapshot and receipt are bounded by the authority's 64 reservations;
    /// durable HTTP-only siblings still cascade through the paged store path.
    /// `message` is why a rejection was given; a sibling's names it as another
    /// request's reason.
    pub fn reply_tools(
        &mut self,
        store: &mut EventStore,
        authority: &crate::tool_authority::ToolPermissionAuthority,
        command: PermissionReplyCommand<'_>,
        message: Option<&str>,
        mint_sibling: impl FnMut() -> Result<DecisionIds, PermissionHttpError>,
    ) -> Result<PermissionReplyEffect, PermissionHttpError> {
        let pending = authority.pending_in(command.session);
        let (mut effect, cascaded) = self.reply_inner(store, command, mint_sibling, &pending)?;
        let reason = message.and_then(rejection_reason);
        let sibling = reason
            .as_ref()
            .map(|reason| format!("rejected with another request: {reason}"));
        let answered = effect
            .take_committed()
            .map(|committed| committed.with_message(reason));
        let cascaded = cascaded
            .into_iter()
            .map(|committed| committed.with_message(sibling.clone()));
        for committed in answered.into_iter().chain(cascaded) {
            match authority.settle(committed) {
                Ok(()) | Err(crate::tool_authority::ToolAuthorizationError::Unknown(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(effect)
    }

    fn reply_inner(
        &mut self,
        store: &mut EventStore,
        command: PermissionReplyCommand<'_>,
        mut mint_sibling: impl FnMut() -> Result<DecisionIds, PermissionHttpError>,
        pending: &[PermissionId],
    ) -> Result<
        (
            PermissionReplyEffect,
            Vec<crate::tool_authority::CommittedPermissionReply>,
        ),
        PermissionHttpError,
    > {
        self.verify_owner(store, &command.owner, command.session, command.id)?;
        let held = store.held_writers();
        let tx = store.governed_transaction()?;
        let row = crate::service::PermissionService::read_row(&tx, command.id)?
            .ok_or_else(|| PermissionHttpError::NotFound(command.id.clone()))?;
        if row.session != command.session.as_str() {
            return Err(PermissionHttpError::NotFound(command.id.clone()));
        }
        match row.status {
            Status::Pending => {}
            Status::Suspended(reason) => {
                return Err(PermissionHttpError::NotLive {
                    id: command.id.clone(),
                    reason,
                });
            }
            Status::Replied => {
                return if exact_retry(&tx, &command)? {
                    Ok((
                        PermissionReplyEffect {
                            outcome: CasOutcome::Applied,
                            committed: None,
                        },
                        Vec::new(),
                    ))
                } else {
                    Ok((
                        PermissionReplyEffect {
                            outcome: CasOutcome::AlreadyTerminal,
                            committed: None,
                        },
                        Vec::new(),
                    ))
                };
            }
            Status::Cancelled => {
                return Ok((
                    PermissionReplyEffect {
                        outcome: CasOutcome::AlreadyTerminal,
                        committed: None,
                    },
                    Vec::new(),
                ))
            }
        }
        let saved_patterns = saved_patterns(&tx, command.id)?;
        msys::check_reply(&row.action, &saved_patterns, command.reply)?;
        if command.reply == PermissionHttpReply::Session && !saved_patterns.is_empty() {
            self.admit_session_patterns(command.session, &row.action, &saved_patterns)?;
        }
        if command.reply == PermissionHttpReply::Always && command.project.is_none() {
            return Err(PermissionHttpError::ProjectRequired);
        }
        if let (PermissionHttpReply::Always, Some(project)) = (command.reply, command.project) {
            admit_rule_patterns(&tx, project, &row.action, &saved_patterns)?;
        }
        append_v2_reply(&tx, &held, &command, &command.decision)?;
        let cascaded = if command.reply == PermissionHttpReply::Reject {
            cascade_reject(&tx, &held, &command, &mut mint_sibling, pending)?
        } else {
            Vec::new()
        };
        tx.commit()?.discard();
        if command.reply == PermissionHttpReply::Session && !saved_patterns.is_empty() {
            self.remember_session(command.session, row.action, saved_patterns)?;
        }
        Ok((
            PermissionReplyEffect {
                outcome: CasOutcome::Applied,
                committed: Some(crate::tool_authority::CommittedPermissionReply::new(
                    command.id.clone(),
                    command.session.clone(),
                    command.reply.canonical(),
                )),
            },
            cascaded,
        ))
    }

    fn remember_session(
        &mut self,
        session: &SessionId,
        action: String,
        patterns: Vec<String>,
    ) -> Result<(), PermissionHttpError> {
        if let Some((_, _, held)) =
            self.session_approvals
                .iter_mut()
                .find(|(held_session, held_action, _)| {
                    held_session == session && held_action == &action
                })
        {
            for pattern in patterns {
                if !held.contains(&pattern) {
                    if held.len() >= MAX_HTTP_PERMISSION_RESOURCES {
                        return Err(PermissionHttpError::ResourceBound {
                            max: MAX_HTTP_PERMISSION_RESOURCES,
                        });
                    }
                    held.push(pattern);
                }
            }
            return Ok(());
        }
        if self.session_approvals.len() >= MAX_HTTP_SESSION_APPROVALS {
            return Err(PermissionHttpError::ApprovalBound {
                max: MAX_HTTP_SESSION_APPROVALS,
            });
        }
        self.session_approvals
            .push((session.clone(), action, patterns));
        Ok(())
    }

    fn admit_session_patterns(
        &self,
        session: &SessionId,
        action: &str,
        patterns: &[String],
    ) -> Result<(), PermissionHttpError> {
        if let Some((_, _, held)) = self
            .session_approvals
            .iter()
            .find(|(held_session, held_action, _)| held_session == session && held_action == action)
        {
            let additions = patterns
                .iter()
                .filter(|pattern| !held.contains(pattern))
                .count();
            if held.len().saturating_add(additions) > MAX_HTTP_PERMISSION_RESOURCES {
                return Err(PermissionHttpError::ResourceBound {
                    max: MAX_HTTP_PERMISSION_RESOURCES,
                });
            }
            return Ok(());
        }
        if self.session_approvals.len() >= MAX_HTTP_SESSION_APPROVALS {
            return Err(PermissionHttpError::ApprovalBound {
                max: MAX_HTTP_SESSION_APPROVALS,
            });
        }
        Ok(())
    }
}
