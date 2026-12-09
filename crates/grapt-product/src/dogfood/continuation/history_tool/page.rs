//! One bounded render batch, using the existing per-call decoder owners.
use super::*;
use grapt_store::session_event_queries::batch;

/// Shared-read groups one render batch may use before calls fall back to
/// their own projection.
#[cfg(test)]
const MAX_BATCH_GROUPS: usize = 8;

impl ToolProjection {
    /// A render group can contain several tools in each message. Chunk calls,
    /// not messages, so every selected tool uses the same bounded shared path.
    #[cfg(test)]
    pub(in crate::dogfood) fn read_batches(
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        targets: &[ToolCallId],
    ) -> ToolProjections {
        Self::read_batches_from(store, artifacts, session, targets)
    }

    pub(in crate::dogfood) fn read_batches_from(
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        targets: &[ToolCallId],
    ) -> ToolProjections {
        targets
            .chunks(batch::TARGETS)
            .flat_map(|group| Self::read_group(store, artifacts, session, group.to_vec()))
            .collect()
    }

    /// Selected projections belong only to this small render batch. Read each
    /// kind once, retaining each target's original decoder, bounds and refusal.
    /// Errors are consumed at the original row, after its own artifact checks.
    ///
    /// A render batch of rows can hold more calls than one shared read
    /// selects, so the calls are read in groups of [`batch::TARGETS`], up to
    /// [`MAX_BATCH_GROUPS`] groups. A call past that is projected on its own,
    /// as every call past the first group was before (SC-HIST-01: on row A
    /// those individual reads were 4 s of one 50-message page).
    #[cfg(test)]
    pub(in crate::dogfood) fn read_batch<'a>(
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        targets: impl Iterator<Item = &'a ToolCallId>,
    ) -> ToolProjections {
        let targets: Vec<_> = targets
            .take(batch::TARGETS * MAX_BATCH_GROUPS)
            .cloned()
            .collect();
        Self::read_batches_from(store, artifacts, session, &targets)
    }

    fn read_group(
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        targets: Vec<ToolCallId>,
    ) -> ToolProjections {
        if targets.is_empty() {
            return HashMap::new();
        }
        // A call under an id the Session recorded twice is projected on its
        // own, which reads the recorded id and keeps only its own rows.
        // A failed read is each call's error, never a retry into absence.
        let reused = match ReusedCalls::read(store, session) {
            Ok(reused) => reused,
            Err(error) => {
                let fault = BatchFault::ReusedIdentities(Arc::new(error));
                return targets
                    .into_iter()
                    .map(|target| (target, Err(fault.clone().into())))
                    .collect();
            }
        };
        if targets.iter().any(|target| reused.involves(target)) {
            return HashMap::new();
        }
        let Some((pages, fault)) = read_pages(store, session, &targets) else {
            return HashMap::new();
        };
        let mut selector = GroupSelector {
            store,
            session,
            targets: &targets,
            fault,
        };
        let Some(reads) = selector.read_all() else {
            return HashMap::new();
        };
        let mut pages = pages.into_iter();
        let mut permissions = reads.permissions.into_iter();
        let mut identities = reads.identities.into_iter();
        let mut hosted_identities = reads.hosted_identities.into_iter();
        let mut outputs = reads.outputs.into_iter();
        let mut projections = HashMap::new();
        for target in targets {
            let reads = TargetReads {
                page: pages.next(),
                permission: permissions.next(),
                identity: identities.next(),
                hosted_identity: hosted_identities.next(),
                output: outputs.next(),
            };
            let projection = project_target(store, artifacts, session, &target, reads, &reused);
            projections.insert(target, projection);
        }
        projections
    }
}

/// One shared kind read: each target's rows, or the error it consumes.
type Selected = Vec<Result<batch::Rows, ToolHistoryError>>;
/// The group's tool-call pages, one per target.
type Pages = Vec<Result<grapt_session::SessionToolCallPage, ToolHistoryError>>;

/// The group's tool-call pages, plus the fault every later shared read
/// reports instead of reading. `None` requests the individual path.
fn read_pages(
    store: &EventStore,
    session: &SessionId,
    targets: &[ToolCallId],
) -> Option<(Pages, Option<BatchFault>)> {
    match SessionHistoryStore::over(store).tool_call_pages_for(session, targets) {
        Ok(Some(pages)) => Some((
            pages
                .into_iter()
                .map(|page| page.map_err(ToolHistoryError::UnreadablePage))
                .collect(),
            None,
        )),
        Ok(None) => None,
        Err(error) => {
            let fault = BatchFault::Page(Arc::new(error));
            let pages = targets.iter().map(|_| Err(fault.clone().into())).collect();
            Some((pages, Some(fault)))
        }
    }
}

#[derive(Debug, Clone)]
pub(in crate::dogfood) enum BatchFault {
    Page(Arc<grapt_session::HistoryReadError>),
    Query(Arc<grapt_store::session_event_queries::SessionQueryError>),
    ReusedIdentities(Arc<ToolHistoryError>),
}

impl std::fmt::Display for BatchFault {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Page(error) => write!(
                formatter,
                "tool continuation history is unreadable: {error}"
            ),
            Self::Query(error) => error.fmt(formatter),
            Self::ReusedIdentities(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for BatchFault {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Page(error) => Some(error.as_ref()),
            Self::Query(error) => Some(error.as_ref()),
            Self::ReusedIdentities(error) => Some(error.as_ref()),
        }
    }
}

/// The shared kind reads of one group. The first fault is reported to every
/// target of each later read instead of reading again.
struct GroupSelector<'a> {
    store: &'a EventStore,
    session: &'a SessionId,
    targets: &'a [ToolCallId],
    fault: Option<BatchFault>,
}

/// The four shared kind reads one group's projections decode.
struct GroupReads {
    permissions: Selected,
    identities: Selected,
    hosted_identities: Selected,
    outputs: Selected,
}

impl GroupSelector<'_> {
    /// Each kind in order; `None` from any requests the individual path.
    fn read_all(&mut self) -> Option<GroupReads> {
        let permissions = self.select(
            "permission.asked.2",
            batch::Selection::Call("$.source.callID"),
        )?;
        let identities = self.select(
            "session.tool.input.started.1",
            batch::Selection::Call("$.callID"),
        )?;
        let hosted_identities = self.select(
            "session.tool.input.started.2",
            batch::Selection::Call("$.callID"),
        )?;
        let outputs = self.select("session.tool.terminal.1", batch::Selection::Model)?;
        Some(GroupReads {
            permissions,
            identities,
            hosted_identities,
            outputs,
        })
    }

    fn select(&mut self, kind: &str, selection: batch::Selection) -> Option<Selected> {
        if let Some(error) = &self.fault {
            return Some(
                self.targets
                    .iter()
                    .map(|_| Err(error.clone().into()))
                    .collect(),
            );
        }
        match batch::read(
            self.store,
            self.session,
            kind,
            self.targets,
            selection,
            MAX_CONTINUATION_ROWS,
        ) {
            Ok(Some(pages)) => Some(pages.rows.into_iter().map(Ok).collect()),
            Ok(None) => None,
            Err(error) => {
                let fault = BatchFault::Query(Arc::new(error));
                let failures = self
                    .targets
                    .iter()
                    .map(|_| Err(fault.clone().into()))
                    .collect();
                self.fault = Some(fault);
                Some(failures)
            }
        }
    }
}

/// One target's share of its group's reads.
struct TargetReads {
    page: Option<Result<grapt_session::SessionToolCallPage, ToolHistoryError>>,
    permission: Option<Result<batch::Rows, ToolHistoryError>>,
    identity: Option<Result<batch::Rows, ToolHistoryError>>,
    hosted_identity: Option<Result<batch::Rows, ToolHistoryError>>,
    output: Option<Result<batch::Rows, ToolHistoryError>>,
}

/// Decode one target's projection from its reads with the per-call owners.
fn project_target(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    target: &ToolCallId,
    reads: TargetReads,
    reused: &ReusedCalls,
) -> Result<ToolProjection, ToolHistoryError> {
    let page = reads.page.ok_or(ToolHistoryError::MissingCallPage)??;
    let permissions = decode_permission_calls(
        reads
            .permission
            .ok_or(ToolHistoryError::MissingPermissionPage)??,
        reused,
    )?;
    let identities = merge_identities(
        decode_tool_identities(
            session,
            reads
                .identity
                .ok_or(ToolHistoryError::MissingIdentityPage)??,
            1,
            reused,
        )?,
        decode_tool_identities(
            session,
            reads
                .hosted_identity
                .ok_or(ToolHistoryError::MissingHostedPage)??,
            2,
            reused,
        )?,
        MAX_CONTINUATION_ROWS,
    )?;
    let calls = assemble_calls(page, permissions, identities, artifacts, None, reused)?;
    let outputs = assemble_raw_outputs(
        reads
            .output
            .ok_or(ToolHistoryError::MissingOutputPage)??
            .into_iter()
            .map(|(seq, data)| (seq, StoredTerminal::read(data.as_bytes())))
            .collect(),
        artifacts,
        None,
        None,
        false,
    )?;
    finish_projection(store, artifacts, session, target, calls, outputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn shared_page_fault_retains_the_history_and_sqlite_causes() -> Result<(), String> {
        let fault = BatchFault::Page(Arc::new(grapt_session::HistoryReadError::Store {
            session: "ses_fixture".to_owned(),
            source: rusqlite::Error::InvalidQuery,
        }));
        let previous = fault.to_string();
        let error = ToolHistoryError::from(fault.clone());
        let source = error
            .source()
            .and_then(Error::source)
            .ok_or("missing shared page cause")?;
        assert!(source.is::<grapt_session::HistoryReadError>());
        assert!(source
            .source()
            .is_some_and(|cause| cause.is::<rusqlite::Error>()));
        assert_eq!(error.to_string(), previous);
        assert_eq!(fault.to_string(), previous);
        Ok(())
    }
}
