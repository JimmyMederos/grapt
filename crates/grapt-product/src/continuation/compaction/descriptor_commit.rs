//! Settle the descriptor and announce its exact committed sequence.
use super::public_event::public_ended;
use super::*;

impl ProductCompactor {
    fn capture_bounded(
        &self,
        text: &str,
        limit: u64,
        sensitivity: Sensitivity,
        invalid: CompactionCommitError,
        truncated: CompactionCommitError,
    ) -> Result<grapt_types::ArtifactRef, CompactionCommitError> {
        let bound = CaptureBound::new(limit, 4096).ok_or(invalid)?;
        let artifact = self
            .continuation
            .artifacts
            .capture(
                std::io::Cursor::new(text.as_bytes()),
                bound,
                ArtifactKind::CapturedOutput,
                sensitivity,
            )
            .map_err(CompactionCommitError::CaptureFailed)?;
        if !artifact.disposition().is_complete() {
            return Err(truncated);
        }
        Ok(artifact.reference().clone())
    }

    fn capture(&self, text: &str) -> Result<grapt_types::ArtifactRef, CompactionCommitError> {
        self.capture_bounded(
            text,
            retained::MAX_SUMMARY_BYTES,
            Sensitivity::Ordinary,
            CompactionCommitError::InvalidCaptureBound,
            CompactionCommitError::TruncatedSummary,
        )
    }

    fn capture_provider(
        &self,
        text: &str,
    ) -> Result<grapt_types::ArtifactRef, CompactionCommitError> {
        self.capture_bounded(
            text,
            retained::MAX_PROVIDER_SUMMARY_BYTES,
            Sensitivity::SecretBearing,
            CompactionCommitError::InvalidProviderCaptureBound,
            CompactionCommitError::TruncatedProviderSummary,
        )
    }

    fn capture_committed_summary(
        &self,
        summary: CommittedSummary<'_>,
        prepared: &mut SummaryPreparation,
    ) -> Result<(CompactionSummary, String, usize), CompactionCommitError> {
        match summary {
            CommittedSummary::Text(text) => Ok((
                CompactionSummary::ClientReadable {
                    artifact: self.capture(text)?,
                },
                se_summary_notice(
                    text,
                    prepared.selection.summary_plan
                        == Some(retained::SummaryPlan::DeterministicFallback),
                ),
                retained_users::labelled_summary(text, true).len(),
            )),
            CommittedSummary::Provider(provider) => {
                let artifact = self.capture_provider(&provider.envelope)?;
                prepared.selection.server = Some(retained::ServerOutcome::Committed {
                    items: provider.items,
                    bytes: provider.bytes,
                    input_tokens: provider.tokens.0,
                    output_tokens: provider.tokens.1,
                    ignored_text_bytes: provider.ignored_text_bytes,
                });
                Ok((
                    CompactionSummary::ProviderBound {
                        artifact,
                        compatibility: provider.compatibility,
                    },
                    provider_notice(provider.items, provider.tokens),
                    provider.bytes,
                ))
            }
        }
    }

    pub(super) fn commit(&self, input: CommitInput<'_>) -> Result<(), CompactionCommitError> {
        let CommitInput {
            id,
            step,
            mut prepared,
            summary,
            verified_evidence,
            trigger,
            rebuilt_estimate,
            server,
        } = input;
        let (summary, text, summary_bytes) =
            self.capture_committed_summary(summary, &mut prepared)?;
        let (evidence_artifact, evidence_bytes) = capture_optional_evidence(
            &self.continuation.artifacts,
            &self.continuation.session,
            &id,
            verified_evidence.as_ref(),
        );
        if server.is_some() {
            prepared.selection.server = server;
        }
        let retained_bytes = prepared
            .retained_bytes
            .checked_add(summary_bytes)
            .and_then(|total| total.checked_add(evidence_bytes))
            .ok_or(CompactionCommitError::RetainedByteOverflow)?;
        prepared.selection.admission =
            self.admission_diagnosis.matching(trigger).map(|diagnosis| {
                retained::AdmissionDiagnosis {
                    trigger: diagnosis.trigger,
                    estimate_basis: diagnosis.estimate_basis.name(),
                    estimate: diagnosis.estimate,
                    rebuilt_estimate,
                    budget: diagnosis.budget,
                    removed_bytes: prepared.removed_bytes,
                    retained_bytes,
                }
            });
        let selection = self.capture(&prepared.selection.encode().to_string())?;
        let window = ContextWindowId::new(self.ids.mint().as_str())
            .ok_or(CompactionCommitError::InvalidWindowId)?;
        let target_epoch = prepared
            .source_epoch
            .next()
            .ok_or(CompactionCommitError::EpochExhausted)?;
        let mut descriptor = CompactionDescriptor::new(CompactionDescriptorParts {
            id,
            source_session: self.continuation.session.clone(),
            source_epoch: prepared.source_epoch,
            target_window: window,
            target_epoch,
            trigger,
            retention_policy: RetentionPolicyVersion::new(retention_policy_for(
                &prepared.selection,
            ))
            .ok_or(CompactionCommitError::InvalidRetentionPolicy)?,
            summary,
            retained: RetainedHistory::DeterministicSelection {
                descriptor: selection.clone(),
            },
            baseline: selection.clone(),
            next_request: NextRequestRef::new(step, selection),
        })
        .map_err(CompactionCommitError::DescriptorRefused)?;
        if let Some(artifact) = evidence_artifact {
            descriptor = descriptor.with_verified_evidence(artifact);
        }
        let event: EventId = format!("evt_{}", self.ids.mint().as_str())
            .parse()
            .map_err(CompactionCommitError::InvalidDescriptorEvent)?;
        let commit = DescriptorCommit {
            session: self.continuation.session.clone(),
            event,
            clock: self.clock.clone(),
            descriptor,
            previous_generation: prepared.previous_generation,
            recent: public_recent::wire_text(prepared.recent)?,
            text,
            hub: self.hub.clone(),
        };
        crate::application::read_projection::blocking(|| {
            self.continuation.gateway.exclusive_blocking(move |inbox| {
                commit.record(inbox).map_err(CompactionCommitError::from)
            })
        })?
    }
}

fn retention_policy_for(selection: &retained::Selection) -> &'static str {
    if selection.summary_plan == Some(retained::SummaryPlan::DeterministicFallback) {
        retained::DETERMINISTIC_FALLBACK_RETENTION_POLICY
    } else if selection.preserved_prefix_until.is_some() {
        retained::RETENTION_POLICY
    } else {
        retained::LEGACY_ORIGINAL_USERS_POLICY
    }
}

pub(super) fn capture_optional_evidence(
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    id: &CompactionId,
    verified_evidence: Option<&VerifiedEvidenceSnapshot>,
) -> (Option<grapt_types::ArtifactRef>, usize) {
    let Some(snapshot) = verified_evidence else {
        return (None, 0);
    };
    match evidence_host::capture_evidence_snapshot(artifacts, snapshot) {
        Ok((art, bytes)) => (Some(art), bytes),
        Err(error) => {
            crate::diagnostics::report(format!(
                "session {session}: compaction {id}: optional verified evidence capture failed, continuing without evidence: {error}"
            ));
            (None, 0)
        }
    }
}

pub(super) struct DescriptorCommit {
    pub(super) session: SessionId,
    pub(super) event: EventId,
    pub(super) clock: Arc<dyn ClockAuthority + Send + Sync>,
    pub(super) descriptor: CompactionDescriptor,
    pub(super) previous_generation: Option<EventId>,
    pub(super) recent: grapt_api::wire::Utf16Text,
    pub(super) text: String,
    pub(super) hub: Arc<grapt_api::wire::DogfoodEventHub>,
}

impl DescriptorCommit {
    pub(super) fn record(
        self,
        inbox: &mut grapt_session::inbox::LentInbox<'_>,
    ) -> Result<(), DescriptorCommitError> {
        let Self {
            session,
            event,
            clock,
            descriptor,
            previous_generation,
            recent,
            text,
            hub,
        } = self;
        let aggregate = grapt_store::AggregateId::Session(session.clone());
        let held = inbox.store().held_writers();
        let tx = inbox
            .store_mut()
            .governed_transaction()
            .map_err(DescriptorCommitError::TransactionFailed)?;
        let current = grapt_store::compaction::latest_descriptor(&tx, &session)
            .map_err(DescriptorCommitError::UnreadableGeneration)?;
        if current.map(|(event, _, _)| event) != previous_generation {
            return Err(DescriptorCommitError::GenerationChanged);
        }
        let mut instructions = grapt_session::instruction::InstructionProjector;
        // A user-requested descriptor settles its pending request in the same
        // transaction; the inbox projector ignores every other trigger.
        let mut inbox_projector = grapt_session::inbox::InboxProjector;
        let created = clock.now().as_millis();
        let outcome = grapt_store::compaction::record(
            &tx,
            &event,
            held.token(&aggregate)
                .map_err(DescriptorCommitError::WriterTokenRefused)?,
            created,
            grapt_store::compaction::CompactionAttempt::Settled(&descriptor),
            &mut [&mut instructions, &mut inbox_projector],
        )
        .map_err(DescriptorCommitError::DescriptorWriteFailed)?;
        let grapt_store::compaction::CompactionOutcome::Settled { seq } = outcome else {
            return Err(DescriptorCommitError::DescriptorRefused);
        };
        tx.commit()
            .map_err(DescriptorCommitError::CommitFailed)?
            .discard();
        // Commit before notify, and notify before releasing the store: the
        // live notice follows durable truth, and no later durable event of this
        // Session can be announced ahead of it, so live sequences never move
        // backwards. A subscriber that misses it re-reads history.
        match public_ended(&event, created, seq, &descriptor, &text, &recent) {
            Ok(notice) => {
                if let Err(error) = hub.publish(&notice) {
                    hub.invalidate_session_because(
                        &session,
                        &format!("compaction notice could not be published: {error}"),
                    );
                }
            }
            Err(error) => hub.invalidate_session_because(
                &session,
                &format!("compaction notice could not be projected: {error}"),
            ),
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DescriptorCommitError {
    #[error("{0}")]
    TransactionFailed(#[source] rusqlite::Error),
    #[error("{0}")]
    UnreadableGeneration(#[source] grapt_store::compaction::CompactionError),
    #[error("{0}")]
    WriterTokenRefused(#[source] grapt_store::WriteError),
    #[error("{0}")]
    DescriptorWriteFailed(#[source] grapt_store::compaction::CompactionError),
    #[error("{0}")]
    CommitFailed(#[source] rusqlite::Error),
    #[error("compaction source generation changed before commit")]
    GenerationChanged,
    #[error("a settled compaction descriptor was refused")]
    DescriptorRefused,
}
