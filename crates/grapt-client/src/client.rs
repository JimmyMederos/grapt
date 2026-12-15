//! The session controller: commands out, durable truth in.
//!
//! This is the "session controller" half of what the god-file map asks for in
//! place of the 3,480-line session component. It owns no rendering and no
//! terminal; it owns the loop that keeps a projection equal to durable truth.
//!
//! ## The invariant the whole type exists to hold
//!
//! > After any sequence of live frames, gaps, drops and restarts, the rendered
//! > projection equals the projection folded from durable truth alone.
//!
//! [`Client::pump`] applies live frames for latency. [`Client::reconcile`]
//! rebuilds from the durable re-list. The invariant says the first can only
//! ever anticipate the second, never diverge from it, and
//! `reconciling_converges_to_durable_truth` witnesses exactly that by building
//! both and comparing.
//!
//! That is why reconciliation REPLACES the view rather than patching it.
//! Patching would need the client to know which of its rendered content came
//! from frames the re-list also contains — and getting that wrong duplicates
//! the transcript, which is the defect
//! `reconnect-cursor-convergence-replay` names. Rebuilding cannot duplicate
//! anything, because it starts from nothing.

use std::collections::BTreeMap;

use crate::bounds::Bounds;
use crate::contract::{
    CatalogOperation, EventEnvelope, FormOperation, McpOperation, Operation, PermissionOperation,
    SessionOperation,
};
use crate::cursor::{Admission, GapReason, StreamState};
use crate::projection::{ProjectionError, SessionView};
#[cfg(test)]
use crate::transport::Transport;
use crate::transport::{FramePoll, TransportError, WireRequest, WireResponse};
mod claude_plugin;
mod grants;
use crate::wire::{PermissionWireId, SessionWireId};
pub use grants::{GrantError, GrantRevocationBodyError};

use history::Page;
use thiserror::Error;

/// The connection the client drives; defined with the transport layer.
pub use crate::connection::{Connection, ResumeToken, StreamBinding};

#[cfg(any(test, feature = "test-double"))]
impl Connection for crate::double::ContractDouble {
    fn subscribed(&self) -> bool {
        crate::double::ContractDouble::subscribed(self)
    }
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        crate::double::ContractDouble::poll_frame(self)
    }
    fn resubscribe(&mut self) {
        crate::double::ContractDouble::resubscribe(self)
    }
    fn retire_stream(&mut self) {
        // The subscription dies and its queued frames with it; durable truth stays.
        crate::double::ContractDouble::restart(self)
    }
}

/// Whether a session-list read reached the Sessions it asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CatalogReach {
    /// The read listed what it found, or found nothing at all.
    #[default]
    Read,
    /// The server stopped among rows it could not read before listing any,
    /// and more remain: "none" would be untrue.
    Stalled,
}

impl CatalogReach {
    /// The reach of one page: no rows yet a continuation is a stall.
    pub(crate) fn of<T>(rows: &[T], next: Option<&str>) -> Self {
        if rows.is_empty() && next.is_some() {
            Self::Stalled
        } else {
            Self::Read
        }
    }
}

/// A title search's matches and how far it reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSearch {
    pub rows: Vec<SessionSummary>,
    pub reach: CatalogReach,
}

/// One row in the session picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionWireId,
    pub title: String,
    /// The session that spawned this one, when one did.
    ///
    /// Carried so the picker can say a row belongs to a subagent rather than
    /// to the user. ABSENT MEANS ROOT, not unread: it is only ever set from a
    /// decoded row.
    pub parent: Option<SessionWireId>,
    pub detail: crate::wire::SessionDetail,
}

/// One outstanding permission ask, as the client sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionAsk {
    pub session_id: SessionWireId,
    pub request_id: PermissionWireId,
    pub title: String,
    /// "tool {action}" plus what the ask will do; see the wire projection.
    pub subtitle: String,
    pub live: bool,
    pub allow_always: bool,
    /// The tool call waiting on this ask, when a tool asked.
    pub call: Option<crate::wire::ToolCallWireId>,
    /// What the ask will do, for display; the answer still names `request_id`.
    pub preview: Option<grapt_api::wire::PermissionPreviewDto>,
}

/// Counters the client can render truthfully.
///
/// These are not telemetry. A user looking at a transcript is entitled to know
/// whether it is complete, and these are how the view says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Diagnostics {
    pub reconciliations: usize,
    pub gaps_observed: usize,
    pub stream_closes: usize,
    /// Live data refused by a transport or client bound.
    pub stream_overflows: usize,
    /// Valid envelopes decoded, including events for another session.
    pub frames_decoded: usize,
    pub frames_applied: usize,
    pub frames_deferred: usize,
    pub duplicates_ignored: usize,
    /// History reads whose walk toward older history FAILED.
    ///
    /// The tail stays live either way; non-zero means some earlier history
    /// could not be read, which the transcript also says.
    pub degraded_reconciliations: usize,
    /// Permission rows the client could not read, or could not key.
    ///
    /// A row naming a session identity the domain refuses is one this client
    /// could never answer. Counting it is what stops an ask vanishing silently
    /// between the server and the screen.
    pub permissions_unreadable: usize,
    /// Permission rows refused by the client's retention bound.
    pub permissions_dropped: usize,
    /// Catalog rows — projects, agents or models — refused by the client's
    /// `max_catalog_rows` bound.
    ///
    /// The bounds now MIRROR the contract's own — 256 for projects and agents,
    /// 2048 for models — so a conformant response is never truncated. This
    /// count remains for anything beyond them, because bounding is correct but
    /// bounding SILENTLY is not: uncounted, a picker showing 512 of 2048 models
    /// looked exactly like a product that has 512, and a user hunting for a
    /// model that is not on screen had no way to learn it was dropped rather
    /// than absent. Absent is not truncated.
    pub catalog_rows_dropped: usize,
}

/// What a refusal MEANS for the person reading it, and whether to try again.
///
/// A bare number is not actionable. `401` and `503` rendered identically as
/// "answered <n>", so a session that needed the user to authenticate looked
/// exactly like one that needed them to wait, and the screen offered no way to
/// tell which. The distinction that matters is whether retrying the same thing
/// can possibly work.
///
/// THE SET IS THE CONTRACT'S OWN, not a general HTTP table. These are the
/// statuses the frozen `openapi.json` documents for these routes, named by the
/// error types it declares for them. An undocumented status gets NO gloss: the
/// number is shown alone rather than dressed in a meaning nothing promised.
fn status_advice(status: u16) -> &'static str {
    match status {
        400 => {
            ": this client sent something the service refuses; retrying it unchanged will not help"
        }
        401 => ": not authenticated; sign in before retrying",
        403 => ": authenticated but not permitted to do this",
        404 => ": it no longer exists here; reopen or pick another",
        409 => ": busy or in conflict with another change; retrying shortly can work",
        413 => ": too large to accept; send less",
        500 => ": the service failed; retrying can work",
        503 => ": the service is unavailable; retrying can work",
        _ => "",
    }
}

/// Why a client operation failed.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ClientError {
    #[error("Rewind outcome unknown. Reopen the affected session before sending or rewinding.")]
    RewindUnconfirmed,
    #[error("A file undo or redo has an unconfirmed outcome. Repeat its /undo apply or /redo apply to reconcile before sending another prompt.")]
    UndoUnconfirmed,
    #[error("{0}")]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Projection(#[from] ProjectionError),
    #[error("{operation} answered {status}{}", status_advice(*status))]
    Status {
        operation: &'static str,
        status: u16,
    },
    #[error("Answer refused: {message}")]
    FormInvalidAnswer {
        operation: &'static str,
        form: crate::wire::FormWireId,
        message: String,
    },
    /// A 400 whose body this client CAN read: the frozen error name and
    /// message, carried so the pane can show WHAT was refused rather than a
    /// status number. The refused route's message is part of the answer, not
    /// a detail of the failure.
    #[error("{operation} answered {status}: {message}")]
    Refused {
        operation: &'static str,
        status: u16,
        message: String,
    },
    #[error("{operation} returned a body this client cannot read: {reason}")]
    Body {
        operation: &'static str,
        reason: String,
    },
    #[error("{0}")]
    GrantRevokeBody(#[from] GrantRevocationBodyError),
    #[error("no session is selected")]
    NoSelection,
    #[error("{0}")]
    Preset(String),
    #[error("no project is selected")]
    NoProject,
    #[error("{0}")]
    Mcp(String),
    #[error("{0}")]
    InvalidInput(&'static str),
    #[error("{0}")]
    Worktree(String),
    #[error("that {what} is not one this location offers")]
    NotOffered { what: &'static str },
    #[error("unsupported --reasoning-effort {0:?} for this model")]
    ReasoningEffort(String),
    #[error("that model is disabled at this location and cannot be selected")]
    NotEnabled,
    #[error("select a project, an agent and a model before composing a prompt")]
    SelectionIncomplete,
    #[error("Unconfirmed. Alt+R retries the original.")]
    Unconfirmed,
    #[error("Edit kept. Alt+R retries the original.")]
    UnconfirmedEdit,
    #[error("Submitted; edit kept. Enter sends the edit.")]
    EarlierSubmitted,
    #[error("Nothing to retry; your draft is kept.")]
    NoUnconfirmedPrompt,
    #[error("Could not prepare your prompt; restart the client.")]
    InputIdentityUnavailable,
    #[error("{held} sessions hold a prompt the server never confirmed; send one of those again before starting another")]
    UnconfirmedElsewhere { held: usize },
    #[error("{0}")]
    Wire(#[from] crate::wire::WireError),
}

#[derive(Debug, Default)]
struct ReadWork {
    /// The open asks need a fresh read.
    permissions_stale: bool,
    forms: FormReads,
    mcp_refresh_needed: bool,
    /// A gateway directory offer's read is in flight on the read lane.
    directory_offer: bool,
}

#[derive(Debug)]
struct FormReads {
    location_dirty: bool,
    session_dirty: bool,
    /// Fences off-loop answers against hints raised after their request.
    session_hints: u64,
}

impl Default for FormReads {
    fn default() -> Self {
        Self {
            location_dirty: true,
            session_dirty: true,
            session_hints: 0,
        }
    }
}

/// The controller.
#[derive(Debug)]
pub struct Client<C: Connection> {
    connection: C,
    bounds: Bounds,
    selected: Option<SessionWireId>,
    diagnostics: Diagnostics,
    reads: ReadWork,
    /// Bumped by every acknowledged close, rename, create, reply or cancel, and
    /// by every permission or form refresh a prepared step applies, so an
    /// off-loop snapshot issued before it is never applied over it.
    acknowledged: u64,
    /// Advanced by every Session, worktree or project selection, so a step
    /// bound to one selection is refused after a round trip back to it.
    selection_stamp: prepared::SelectionStamp,
    recovery: recovery::Recovery,
    /// The resume frontier, the retained suffix after it, and what a cut
    /// holds aside until the next stream's first frame answers.
    resume: resume::Resume,
    worktree: worktree::State,
    preset: crate::preset::State,
    catalog_refresh: catalog_refresh::State,
    command_catalog: command_catalog::State,
    /// Live event cursor, snapshot positions, gap recovery, and tool refresh walk.
    stream: stream_tracking::StreamTracking,
    /// Retained session catalog, bounded LRU view cache, observations, and paging window.
    store: session_store::SessionStore,
    /// Project gateway rows, active location/launch scope, and agent/model rosters.
    catalogs: project_catalogs::ProjectCatalogs,
    /// MCP server catalog, watch list, auth flow, and content request state.
    mcp: mcp_state::McpState,
    /// Pending permission asks, session/location forms, and sandbox grants.
    authority: authority_state::AuthorityState,
    /// Prompt input identity, held unconfirmed prompts, promoted inputs, and undo/rewind state.
    submissions: submission_state::SubmissionState,
    /// Workspace-level account status, diff, and usage summary caches.
    workspace: workspace_state::WorkspaceState,
    claude_plugin: claude_plugin::State,
    sandbox_worktree_config_preview: Option<sandbox_worktree_config::Preview>,
    side_session: Option<SessionWireId>,
    draft_creation: creation::Draft,
}

impl<C: Connection> Client<C> {
    pub fn new(connection: C, bounds: Bounds) -> Self {
        Self {
            connection,
            bounds,
            selected: None,
            diagnostics: Diagnostics::default(),
            reads: ReadWork::default(),
            acknowledged: 0,
            selection_stamp: prepared::SelectionStamp::default(),
            recovery: recovery::Recovery::default(),
            resume: resume::Resume::default(),
            worktree: worktree::State::default(),
            preset: crate::preset::State::default(),
            catalog_refresh: catalog_refresh::State::default(),
            command_catalog: command_catalog::State::default(),
            stream: stream_tracking::StreamTracking::default(),
            store: session_store::SessionStore::default(),
            catalogs: project_catalogs::ProjectCatalogs::default(),
            mcp: mcp_state::McpState::default(),
            authority: authority_state::AuthorityState::default(),
            submissions: submission_state::SubmissionState::default(),
            workspace: workspace_state::WorkspaceState::default(),
            claude_plugin: claude_plugin::State::default(),
            sandbox_worktree_config_preview: None,
            side_session: None,
            draft_creation: creation::Draft::default(),
        }
    }

    /// Mint prompt input ids from `ids` rather than the client's own source:
    /// a deterministic one in a witness.
    pub fn with_input_ids(
        mut self,
        ids: std::sync::Arc<dyn grapt_types::IdAuthority + Send + Sync>,
    ) -> Self {
        self.submissions.input_ids = Some(ids);
        self
    }

    /// The bound set this client was built with.
    ///
    /// The app reads it so the composer can refuse a paste the wire would
    /// refuse, rather than letting the user finish a prompt that cannot be
    /// sent. One bound set, read where it is needed, not copied.
    pub fn bounds(&self) -> Bounds {
        self.bounds
    }

    pub fn sessions(&self) -> &[SessionSummary] {
        &self.store.sessions
    }

    /// Whether the last session-list read could list anything.
    pub fn catalog_reach(&self) -> CatalogReach {
        self.store.catalog_reach
    }

    pub fn permissions(&self) -> &[PermissionAsk] {
        self.authority.permissions()
    }

    pub fn selected(&self) -> Option<&SessionWireId> {
        self.selected.as_ref()
    }

    pub fn diagnostics(&self) -> Diagnostics {
        self.diagnostics
    }

    /// How many rows of the current baseline this client read but cannot draw.
    ///
    /// Exposed so the screen can say so. It is NOT a gap: see
    /// `DurableCursor::presentation_unsupported`.
    pub fn unsupported_rows(&self) -> usize {
        self.stream.unsupported_rows()
    }

    pub fn stream_state(&self) -> &StreamState {
        self.stream.cursor.state()
    }

    /// The projection for the selected session, if one is selected.
    pub fn view(&self) -> Option<&SessionView> {
        self.selected
            .as_ref()
            .and_then(|id| self.store.views.get(id))
    }

    pub fn view_of(&self, session: &SessionWireId) -> Option<&SessionView> {
        self.store.views.get(session)
    }

    /// The ONE place a response enters this client.
    ///
    /// ## Why this function exists at all
    ///
    /// Review blocker 4 reopened at exactly this seam. The byte bound lived in
    /// `raw`, and `json` was a SECOND, separate path that called
    /// `connection.call` itself and handed the body straight to
    /// `serde_json::from_slice`. Permission list and permission reply took that
    /// path. So the bound was real, tested, and simply not on the route half
    /// the operations used — and no test noticed, because every test that
    /// exercised the bound went through `raw`.
    ///
    /// A bound with two ingress paths is a bound on one of them. The cure is
    /// not another check in `json`; it is that there is no longer a second
    /// path. This is the only function in the crate that calls
    /// `Connection::call`, and `tests/single_ingress.rs` asserts that
    /// mechanically over the source, because "we will remember to route
    /// through it" is precisely the assurance that failed here once already.
    ///
    /// The status check comes BEFORE the byte bound deliberately: a 500 with a
    /// huge body should be reported as the 500 it is, not as an oversized
    /// response, or the operator chases the wrong fault.
    fn ingest(
        &mut self,
        operation: Operation,
        session: Option<&SessionWireId>,
        request: Option<&dyn crate::wire::Spelled>,
        body: Option<Vec<u8>>,
        location: Option<&str>,
        page: Option<Page<'_>>,
    ) -> Result<Vec<u8>, ClientError> {
        self.refused()?;
        let wire = self.wire(operation, session, request, body, location, page)?;
        // A synchronous call is host-started I/O: it never coexists with a
        // pending resume.
        self.abandon_resume();
        let response = self.connection.call(&wire)?;
        let bytes = self.accept_response(operation, response)?;
        if offloop::acknowledges(operation) {
            self.acknowledged = self.acknowledged.wrapping_add(1);
        }
        Ok(bytes)
    }

    /// The request `ingest` sends, built from the client's state.
    fn wire(
        &self,
        operation: Operation,
        session: Option<&SessionWireId>,
        request: Option<&dyn crate::wire::Spelled>,
        body: Option<Vec<u8>>,
        location: Option<&str>,
        page: Option<Page<'_>>,
    ) -> Result<WireRequest, ClientError> {
        let mut wire = WireRequest::new_typed(operation, session, request)?;
        if let Some(body) = body {
            wire = wire.with_body(body);
        }
        match page {
            Some(Page::Sessions { search, limit }) => {
                wire = wire
                    .with_query("search", search)
                    .with_query("limit", &limit.to_string())
                    .with_query("order", "desc");
            }
            Some(Page::First { order }) => wire = wire.with_query("order", order),
            Some(Page::Window { cursor, descending }) => {
                wire = paged_history::window_request(
                    session.ok_or(ClientError::NoSelection)?,
                    cursor,
                    descending,
                )?;
            }
            None => {}
        }
        // Location and paging are named parameters rather than an open query
        // builder, keeping route addressing and response validation here.
        let mcp_catalog = matches!(
            operation,
            Operation::Mcp(McpOperation::List) | Operation::Mcp(McpOperation::Inspect)
        );
        // A saved Session may have a nested cwd. Its identity is the complete
        // MCP coordinate; the checkout root would conflict with that placement.
        let location = location.filter(|_| !mcp_catalog || session.is_none());
        if let Some(directory) = location {
            wire = wire.with_query("location[directory]", directory);
        }
        if matches!(
            operation,
            Operation::Catalog(CatalogOperation::ProjectCurrent)
                | Operation::Catalog(CatalogOperation::AgentList)
                | Operation::Catalog(CatalogOperation::ModelList)
                | Operation::Catalog(CatalogOperation::ModelDefault)
                | Operation::Form(FormOperation::RequestList)
        ) {
            let query_session = session.or_else(|| {
                self.catalog_refresh
                    .binding
                    .as_ref()
                    .filter(|bound| {
                        location.is_some_and(|dir| {
                            dir == bound.project.worktree || dir == bound.directory
                        })
                    })
                    .map(|bound| &bound.session)
            });
            if let Some(session) = query_session {
                wire = wire.with_query("session", crate::wire::Spelled::spelled(session));
            }
        }
        Ok(wire)
    }

    // -----------------------------------------------------------------------
    // Selection: project, agent, model
    // -----------------------------------------------------------------------
    //
    // The essential journey starts before a session exists. The frozen frontend
    // opens on a project gateway, then an agent roster, and keeps a model picker
    // reachable from the composer; R5 owes that flow rather than a reduced one,
    // and the client is where "before chatting" is enforced rather than merely
    // documented — see [`Client::create_session`], which REFUSES without a
    // complete selection.

    /// Refresh the session picker, decoding the REAL `SessionsResponseDto`.
    pub fn refresh_sessions(&mut self) -> Result<(), ClientError> {
        let bytes = self.ingest(
            Operation::Session(SessionOperation::List),
            None,
            None,
            None,
            None,
            None,
        )?;
        self.accept_sessions(&bytes)
    }

    fn accept_sessions(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        let (rows, next) = crate::wire::decode_sessions_page(bytes)?;
        self.store.catalog_reach = CatalogReach::of(&rows, next.as_deref());
        if self.store.catalog_reach == CatalogReach::Stalled {
            // Nothing new was read: the catalog shown before stays.
            return Ok(());
        }
        let incomplete = next.is_some() || rows.len() > self.bounds.max_retained_sessions;
        let current = self
            .store
            .sessions
            .iter()
            .find(|row| Some(&row.id) == self.selected.as_ref())
            .cloned();
        self.store.sessions = rows
            .into_iter()
            .take(self.bounds.max_retained_sessions)
            .map(|row| SessionSummary {
                // The identity is CARRIED, not re-stringified. `decode_sessions`
                // already parsed it through the real DTO codec; the previous
                // revision took `.as_inner().to_string()` here and threw that
                // parse away one line after making it.
                id: row.id,
                title: row.title,
                parent: row.parent,
                detail: row.detail,
            })
            .collect();
        if let Some(current) = current
            .filter(|row| incomplete && !self.store.sessions.iter().any(|new| new.id == row.id))
        {
            self.remember_session(current);
        }
        self.store
            .activity
            .retain(|id, _| self.store.sessions.iter().any(|row| &row.id == id));
        let selected = self.selected.clone();
        self.store.observations.retain(|id, _| {
            selected.as_ref() == Some(id) || self.store.sessions.iter().any(|row| &row.id == id)
        });
        Ok(())
    }

    /// Create a session and select it, through the REAL request/response DTOs.
    ///
    /// Takes no title, because the contract's `SessionCreateRequestDto` has no
    /// title field — it carries id, agent, model and location only. The server
    /// names the session. The previous revision invented a `{"title": ...}`
    /// request key and the double dutifully honoured it, which is the same
    /// class of defect as the invented response shapes.
    ///
    /// It carries the SELECTION, and refuses without a complete one. A session
    /// created from an empty request is created against the server's defaults,
    /// which is how a client ends up showing "agent: build, model: Fast" over a
    /// session that is neither.
    pub fn create_session(&mut self) -> Result<SessionWireId, ClientError> {
        let body = self.launch_create_body()?;
        let bytes = self.create_request(body)?;
        self.select_created_session(&bytes)
    }

    /// Select a session, establishing its durable baseline.
    /// Always reconcile: a previous partial history is not a durable baseline.
    pub fn select(&mut self, session: &SessionWireId) -> Result<(), ClientError> {
        self.enter_session(session)?;
        // A view is a prerequisite for the rest, so this one stops the open.
        self.reconcile(session)?;
        if self.submissions.rewind_uncertain.as_ref() == Some(session) {
            self.submissions.rewind_uncertain = None;
        }

        // BOTH READS ARE ATTEMPTED, and the first error is reported only after
        // both have run.
        //
        // Sequencing them with `?` made the earlier of the two a gate on the
        // later: a refused subagent read skipped the form refresh entirely, so
        // the previous session's pending interaction stayed on screen and the
        // new session could not recover it without another open. One optional
        // field failing must not decide whether a waiting question is visible.
        let subagent = self.refresh_subagent_model(session);
        let forms = self.refresh_forms();
        let effort = self
            .refresh_selected_model(session)
            .and_then(|()| self.apply_launch_effort());
        subagent.and(forms).and(effort)
    }

    /// The I/O-free start of selecting `session`: leaving another Session
    /// ends its operator work and session-scoped state.
    pub(super) fn enter_session(&mut self, session: &SessionWireId) -> Result<(), ClientError> {
        if self.selected.as_ref() != Some(session) {
            self.cancel_mcp_catalog();
            self.cancel_operator_request();
            self.mcp.login = None;
            self.mcp.approval = None;
        }
        self.prepare_session_selection(session)
    }

    /// Enter `session` off the loop, keeping the current choices: the
    /// snapshot goes to the recovery read, the forms to the host's form read.
    pub(super) fn enter_opened(
        &mut self,
        session: &SessionWireId,
        subagents: Option<crate::wire::ModelRow>,
    ) -> Result<(), ClientError> {
        self.enter_session(session)?;
        self.request_history();
        if self.submissions.rewind_uncertain.as_ref() == Some(session) {
            self.submissions.rewind_uncertain = None;
        }
        self.catalogs.set_subagent_model(subagents);
        Ok(())
    }

    /// Rebuild one session's projection from durable truth, newest first.
    ///
    /// ONE page — the newest — is read, folded and installed, and the client is
    /// live on it. Opening a long session therefore costs one page however
    /// long the session is. Older pages follow in the background
    /// ([`history`]); what they have not yet covered is reported as
    /// [`history::OlderHistory`], never as a gap, because a gap means the tail
    /// may be wrong and the tail is exactly what this page established.
    ///
    /// The previous revision walked every page oldest-first before installing,
    /// and stayed reconciling unless the walk finished: past 64 pages a session
    /// never went live, and recovery re-walked all 64 about once a second.
    pub fn reconcile(&mut self, session: &SessionWireId) -> Result<(), ClientError> {
        // A refused service is read no more, not even through a queued read.
        self.refused()?;
        self.begin_tail();
        // The snapshot is read once this stream's first frame has arrived. A
        // wait is queued, and the queued read applies its bound (this caller
        // has no clock).
        if !self.stream.positions.proven {
            self.request_history();
            return Ok(());
        }
        self.read_snapshot(session)?;
        // A snapshot queued for retry reads the queued inputs after it.
        if !self.history_blocks_stream() {
            self.request_queued_inputs(session);
        }
        Ok(())
    }

    /// Interrupt the selected session.
    pub fn interrupt(&mut self) -> Result<(), ClientError> {
        let Some(session) = self.selected.clone() else {
            return Err(ClientError::NoSelection);
        };
        self.interrupt_session(&session)
    }

    /// Interrupt one named family member without changing the viewed session.
    pub fn interrupt_session(&mut self, session: &SessionWireId) -> Result<(), ClientError> {
        self.interrupt_session_with_pending(session, false)
    }

    fn interrupt_session_with_pending(
        &mut self,
        session: &SessionWireId,
        resume_pending: bool,
    ) -> Result<(), ClientError> {
        if resume_pending {
            let observed = self.view().and_then(|view| match &view.execution {
                crate::projection::ExecutionState::Running { execution_id } => {
                    Some(execution_id.clone())
                }
                _ => None,
            });
            self.interrupt_session_and_resume(session, observed.as_ref())
        } else {
            self.send_interrupt(session, crate::wire::encode_interrupt()?)
        }
    }

    /// Stop only `execution`. When it has already ended the service refuses,
    /// rather than stopping whatever started after it.
    pub fn interrupt_execution(
        &mut self,
        session: &SessionWireId,
        execution: &crate::wire::ExecutionWireId,
    ) -> Result<(), ClientError> {
        self.send_interrupt(session, crate::wire::encode_interrupt_execution(execution)?)
    }

    /// Stop the execution observed at dispatch, then resume admitted input.
    /// An independent command worker need not attach or re-read the Session.
    pub fn interrupt_session_and_resume(
        &mut self,
        session: &SessionWireId,
        observed: Option<&crate::wire::ExecutionWireId>,
    ) -> Result<(), ClientError> {
        self.send_interrupt(session, crate::wire::encode_interrupt_and_resume(observed)?)
    }

    fn send_interrupt(
        &mut self,
        session: &SessionWireId,
        body: Vec<u8>,
    ) -> Result<(), ClientError> {
        self.ingest(
            Operation::Session(SessionOperation::Interrupt),
            Some(session),
            None,
            Some(body),
            None,
            None,
        )?;
        Ok(())
    }

    /// Refresh outstanding permission asks across sessions.
    /// Which model this session's SUBAGENTS run as, when it has been read.
    ///
    /// THREE STATES, not two. `None` is "not read"; `Some(None)` is the
    /// contract's NULL, meaning subagents inherit the agent's model; and
    /// `Some(Some(row))` is an explicit selection. Collapsing the first two
    /// would report "nobody said" where the product said "the default".
    pub fn subagent_model(&self) -> Option<Option<&crate::wire::ModelRow>> {
        self.catalogs.subagent_model.as_ref().map(Option::as_ref)
    }

    /// Read the subagent model for one session.
    pub fn refresh_subagent_model(
        &mut self,
        session: &crate::wire::SessionWireId,
    ) -> Result<(), ClientError> {
        let bytes = self.ingest(
            Operation::Session(SessionOperation::SubagentModelGet),
            Some(session),
            None,
            None,
            None,
            None,
        )?;
        self.catalogs
            .set_subagent_model(crate::wire::decode_subagent_model(&bytes)?);
        Ok(())
    }

    /// The reason the client is reconciling, if it is.
    pub fn gap_reason(&self) -> Option<&GapReason> {
        match self.stream.cursor.state() {
            StreamState::Reconciling { reason } => Some(reason),
            StreamState::Live => None,
        }
    }

    /// Whether the event stream is currently being replaced after a
    /// watched-Session change.
    pub fn stream_replacing(&self) -> bool {
        self.connection.stream_replacing()
    }

    /// Borrow the peer, for witnesses that drive the far side.
    ///
    /// Named `peer_mut` rather than the obvious spelling because
    /// `grapt-store`'s F3B1b resurrection guard bans that identifier
    /// tree-wide by substring, and a guard protecting a landed invariant
    /// outranks one accessor's preferred name.
    pub fn peer_mut(&mut self) -> &mut C {
        &mut self.connection
    }
}

#[cfg(test)]
mod tests;

mod activity;
mod export;
mod session_export {
    //! A Session's exported history and the paged read that collects it: the
    //! data both the export steps and their answers carry.
    use crate::wire::{MessageWireId, SessionWireId};
    use grapt_api::wire::SessionMessageInfoDto;
    use std::collections::BTreeSet;

    /// Public DTO rows in source order. No projection or retention truncation.
    #[derive(Debug, serde::Serialize)]
    pub struct SessionExport {
        #[serde(rename = "sessionID")]
        pub session: SessionWireId,
        pub data: Vec<SessionMessageInfoDto>,
    }

    /// An export in progress: the rows read so far and what each next page
    /// must not repeat.
    #[derive(Debug)]
    pub(super) struct Reading {
        pub(super) export: SessionExport,
        pub(super) cursor: Option<String>,
        pub(super) cursors: BTreeSet<String>,
        pub(super) ids: BTreeSet<MessageWireId>,
        pub(super) bytes_read: usize,
        pub(super) pages: usize,
    }
}
pub use session_export::SessionExport;
mod history_install;
mod history_move {
    //! The page moves a reader can ask the bounded history for.

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HistoryMove {
        Older,
        Newer,
        Beginning,
        Latest,
        /// Undo the most recent page movement without issuing another read.
        Cancel,
    }
}
mod observation;
mod paged_history;
pub use history_move::HistoryMove;
mod authority;
mod catalog_refresh;
mod catalogs;
mod command_catalog;
mod creation;
pub use creation::{draft_unfinished, DraftCreationError};
mod fork;
mod gateway;
mod history;
mod location_forms;
mod mcp_auth;
mod mcp_content;
mod side;
mod worktree;
mod worktree_attachment;
pub use history::OlderHistory;
mod launch;
mod recovery;
mod resume;
pub use activity::SessionActivity;
mod held_input;
mod streaming;
mod submission;
mod tool_refresh;
mod tool_refresh_walk;
pub use recovery::{ConnectionStatus, RECONNECT_RETRY_MAX};

mod effort;
mod presets;
mod status;

mod rewind;
pub use prepared::ShownPrompt;
mod sandbox_worktree_config;
mod undo;

mod commands;
mod sessions;
mod usage_days {
    //! The usage this device recorded, read on request and kept until the next read.
    use super::prepared::{Accepted, Done, Route, Step};
    use super::*;
    use crate::wire::UsageDays;

    impl<C: Connection> Client<C> {
        /// The last usage read: absent until one is answered, then the days or
        /// why they could not be read.
        pub fn usage_days(&self) -> Option<Result<&UsageDays, &ClientError>> {
            self.workspace.usage_days()
        }

        /// Read the recorded usage off the loop: the last 26 weeks, by UTC day.
        pub fn prepare_usage_days(&mut self) -> Result<PreparedCall, ClientError> {
            self.prepare_call(
                Step::UsageDays,
                Route::new(Operation::Catalog(CatalogOperation::UsageDays), None),
            )
        }

        /// Any answer, readable or not, replaces the last one: a refusal is kept
        /// as the reason there are no days to show.
        pub(super) fn accept_usage_days(
            &mut self,
            answer: Result<Vec<u8>, ClientError>,
        ) -> Result<Accepted, ClientError> {
            self.workspace.set_usage_days(
                answer.and_then(|bytes| Ok(crate::wire::decode_usage_days(&bytes)?)),
            );
            Ok(Accepted::Done(Done::Applied))
        }
    }
}
mod workspace_diff;

mod offloop;
pub use offloop::{PeriodicRead, PreparedRead};
pub use paged_history::PreparedPreview;
mod offloop_commands;
mod offloop_forms;
pub use offloop_forms::FormCall;
mod prepared;
mod step_answers;
pub use prepared::{Accepted, Done, FormAt, McpContent, PreparedCall, SelectionStamp};
mod authority_state;
mod mcp_state;
mod project_catalogs;
mod refusal;
mod response;
mod session_store;
mod snapshot;
mod stream_tracking;
mod submission_state;
mod workspace_state;
