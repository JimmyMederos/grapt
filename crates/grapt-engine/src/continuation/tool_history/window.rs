//! Reads of the same durable window share the session's id resolution.
use super::{assemble_calls, permission_calls_for, tool_identities, ToolRowsError};
use crate::continuation::reused::{ReusedCalls, ReusedCallsError};
use crate::continuation::rows::{
    BoundedWindow, PermissionCall, StoredCall, StoredOutput, WindowError, MAX_CONTEXT_BYTES,
};
use crate::continuation::tool_outputs::{self, ToolOutputFormatHost};
use grapt_session::SessionHistoryStore;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::EventStore;
use grapt_types::{SessionId, ToolCallId};
use std::borrow::Cow;

/// Standalone readers take an EventStore. Within one planning pass, they
/// can instead borrow the session labels and the already decoded asks.
/// Only the window owner can supply shared data, with its original bounds.
#[derive(Clone, Copy)]
pub struct ToolRead<'a> {
    pub(super) store: &'a EventStore,
    shared: Option<&'a ToolWindow<'a>>,
    pub(super) permissions: Option<&'a [PermissionCall]>,
}

impl std::fmt::Debug for ToolRead<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRead")
            .field("window", &self.shared.map(|read| read.window))
            .field("permission_count", &self.permissions.map(<[_]>::len))
            .finish_non_exhaustive()
    }
}

impl<'a> From<&'a EventStore> for ToolRead<'a> {
    fn from(store: &'a EventStore) -> Self {
        Self {
            store,
            shared: None,
            permissions: None,
        }
    }
}

impl<'a> ToolRead<'a> {
    pub(super) fn asks(
        self,
        session: &SessionId,
        window: BoundedWindow,
    ) -> Option<&'a [PermissionCall]> {
        let original = self.shared?;
        self.permissions.filter(|_| {
            original.session == session
                && original.window.from == window.from
                && original.window.until == window.until
                && original.window.max_rows == window.max_rows
        })
    }

    pub(super) fn labels(
        self,
        session: &SessionId,
    ) -> Result<Cow<'a, ReusedCalls>, ReusedCallsError> {
        match self.shared.filter(|read| read.session == session) {
            Some(read) => Ok(Cow::Borrowed(&read.reused)),
            None => ReusedCalls::read(self.store, session).map(Cow::Owned),
        }
    }
}

/// The id history spans the session, including rewound rows. All other
/// reads use the bounds of this window. Never reuse a window across probes.
pub(in crate::continuation) struct ToolWindow<'a> {
    pub(super) store: &'a EventStore,
    pub(super) session: &'a SessionId,
    pub(super) artifacts: &'a FilesystemArtifactStore,
    pub(super) host: &'a dyn ToolOutputFormatHost,
    pub(super) window: BoundedWindow,
    pub(in crate::continuation) reused: Cow<'a, ReusedCalls>,
}

impl<'a> ToolWindow<'a> {
    pub(in crate::continuation) fn read(
        source: ToolRead<'a>,
        session: &'a SessionId,
        artifacts: &'a FilesystemArtifactStore,
        host: &'a dyn ToolOutputFormatHost,
        window: BoundedWindow,
    ) -> Result<Self, ReusedCallsError> {
        Ok(Self {
            store: source.store,
            session,
            artifacts,
            host,
            window,
            reused: source.labels(session)?,
        })
    }

    fn permissions(
        &self,
        target: Option<&ToolCallId>,
    ) -> Result<Vec<PermissionCall>, ToolRowsError> {
        permission_calls_for(
            self.store,
            self.session,
            self.host,
            (self.window.from, self.window.until),
            target,
            self.window.max_rows,
            &self.reused,
        )
    }

    pub(in crate::continuation) fn shared(&self) -> ToolRead<'_> {
        ToolRead {
            store: self.store,
            shared: Some(self),
            permissions: None,
        }
    }

    pub(in crate::continuation) fn calls(
        &self,
        target: Option<&ToolCallId>,
        budget: Option<&mut usize>,
    ) -> Result<Vec<StoredCall>, WindowError> {
        self.read_calls(target, budget, None)
    }

    pub(super) fn read_calls(
        &self,
        target: Option<&ToolCallId>,
        budget: Option<&mut usize>,
        known_permissions: Option<&[PermissionCall]>,
    ) -> Result<Vec<StoredCall>, WindowError> {
        let (store, session, window, reused) =
            (self.store, self.session, self.window, &self.reused);
        let shown = target;
        let recorded = target.map(|target| reused.recorded(target));
        let target = recorded.as_ref();
        let history = SessionHistoryStore::over(store);
        let page = match (target, window.from, window.until) {
            (Some(target), _, _) => history.tool_call_page_for(session, target),
            (None, Some(from), Some(until)) => {
                if window.max_rows == grapt_session::MAX_TOOL_CALL_PAGE_ROWS {
                    history.tool_call_page_window_from(session, from, until)
                } else {
                    history.tool_call_page_window_from_bounded(
                        session,
                        from,
                        until,
                        window.max_rows,
                        MAX_CONTEXT_BYTES,
                    )
                }
            }
            (None, Some(from), None) => history.tool_call_page_from(session, from),
            (None, None, Some(until)) => history.tool_call_page_window(session, until),
            (None, None, None) => history.tool_call_page(session),
        }
        .map_err(|source| WindowError::History {
            prefix: "tool continuation history is unreadable",
            source,
        })?;
        let selected;
        let permissions = match known_permissions {
            Some(rows) => rows,
            None => {
                selected = self.permissions(target)?;
                &selected
            }
        };
        let identities = tool_identities(
            store,
            session,
            (window.from, window.until),
            target,
            window.max_rows,
            reused,
        )?;
        let mut calls = assemble_calls(
            page,
            permissions,
            identities,
            self.artifacts,
            budget,
            reused,
        )?;
        if let Some(shown) = shown {
            calls.retain(|call| call.call == *shown);
        }
        Ok(calls)
    }

    fn terminals(
        &self,
        target: Option<&ToolCallId>,
    ) -> Result<Vec<(u64, StoredTerminal)>, ToolRowsError> {
        Ok(self
            .reused
            .terminals(
                self.store,
                self.session,
                (self.window.from, self.window.until),
                target,
                self.window.max_rows,
            )?
            .into_iter()
            .map(|row| (row.seq, row.terminal))
            .collect())
    }

    pub(super) fn projected(
        &self,
        calls: &[StoredCall],
    ) -> Result<Vec<StoredOutput>, ToolRowsError> {
        tool_outputs::assemble_outputs(
            self.host,
            self.terminals(None)?,
            self.artifacts,
            None,
            Some(calls),
            true,
        )
        .map_err(ToolRowsError::from)
    }

    pub(in crate::continuation) fn outputs(
        &self,
        target: Option<&ToolCallId>,
        budget: Option<(&mut usize, &[StoredCall])>,
    ) -> Result<Vec<StoredOutput>, WindowError> {
        let rows = self.terminals(target)?;
        let context_calls = if target.is_none() && budget.is_none() {
            Some(self.calls(None, None)?)
        } else {
            None
        };
        tool_outputs::assemble_outputs(
            self.host,
            rows,
            self.artifacts,
            budget,
            context_calls.as_deref(),
            false,
        )
    }
}
