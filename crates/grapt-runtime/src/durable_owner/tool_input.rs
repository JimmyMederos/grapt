//! Tool identity, optional ToolLens projection, and input are one intent segment.
use std::collections::BTreeMap;
use std::sync::Arc;

use grapt_types::tool_lens::{LensId, LensPin};

use super::*;

type ProjectorSourceFn = dyn Fn() -> (LensPin, BTreeMap<String, String>) + Send + Sync;
type ProjectedObserverFn = dyn Fn() + Send + Sync;
type IntendedToolFn = dyn Fn(&str) -> Option<String> + Send + Sync;

/// Pure pre-commit wire-to-canonical name projector owned by a Step's attempt
/// owner. Resolves only tool names (never full arguments) before durable
/// commitment so `session.tool.input.started.2` always records the canonical
/// name while `session.tool.call.projected.1` records the originating lens and
/// wire name atomically in the same governed transaction.
#[derive(Clone)]
pub struct CallProjector {
    source: Arc<ProjectorSourceFn>,
    on_projected: Option<Arc<ProjectedObserverFn>>,
    intended: Option<Arc<IntendedToolFn>>,
}

impl std::fmt::Debug for CallProjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallProjector").finish_non_exhaustive()
    }
}

impl CallProjector {
    pub fn new(lens: LensPin, wire_to_canonical: BTreeMap<String, String>) -> Self {
        Self {
            source: Arc::new(move || (lens, wire_to_canonical.clone())),
            on_projected: None,
            intended: None,
        }
    }

    /// Construct a projector backed by the execution's live selected lens
    /// handle and an optional observational callback invoked whenever a
    /// `session.tool.call.projected.1` row is appended.
    pub fn dynamic(
        source: Arc<ProjectorSourceFn>,
        on_projected: Option<Arc<ProjectedObserverFn>>,
    ) -> Self {
        Self {
            source,
            on_projected,
            intended: None,
        }
    }

    /// Record a name no tool answers to as the tool `intended` says will run
    /// for it. The name the provider sent stays in the projection.
    pub fn with_intended_tool(mut self, intended: Arc<IntendedToolFn>) -> Self {
        self.intended = Some(intended);
        self
    }

    /// Resolve a provider-emitted wire tool name against the current active
    /// lens to `(lens, canonical, emit_projection)`. Returns
    /// `emit_projection = false` for unrenamed canonical lenses so
    /// `canonical@1`/`canonical@2` write zero extra durable rows.
    pub fn resolve(&self, wire_tool: &str) -> (LensPin, String, bool) {
        let (lens, wire_to_canonical) = (self.source)();
        let canonical = wire_to_canonical
            .get(wire_tool)
            .cloned()
            .or_else(|| self.intended.as_ref()?(wire_tool))
            .unwrap_or_else(|| wire_tool.to_owned());
        let has_renames = wire_to_canonical
            .iter()
            .any(|(wire, target)| wire != target);
        let emit_projection =
            lens.id != LensId::Canonical || canonical.as_str() != wire_tool || has_renames;
        (lens, canonical, emit_projection)
    }
}

pub(super) struct Identity {
    id: EventId,
    version: grapt_types::EventVersion,
    created_ms: i64,
    fact: grapt_store::event::session_tool_identity::ToolInputIdentity,
    projection: Option<(
        EventId,
        grapt_store::event::session_tool_projection::ToolCallProjection,
        Option<Arc<ProjectedObserverFn>>,
    )>,
}

impl Identity {
    pub(super) fn record(
        &self,
        tx: &grapt_store::GovernedTransaction<'_>,
        session: &grapt_types::SessionId,
        writer: FencedWriter,
    ) -> Result<(), OwnerError> {
        let data = grapt_store::event::session_tool_identity::encode(&self.fact);
        EventStore::append_within(
            tx,
            grapt_store::AppendInput {
                id: &self.id,
                aggregate: AggregateId::Session(session.clone()),
                writer,
                kind_name: "session.tool.input.started",
                version: self.version,
                created_ms: self.created_ms,
                data: &data,
            },
            &mut [],
        )
        .map_err(write)?;
        if let Some((proj_id, projection, on_projected)) = &self.projection {
            let proj_data = grapt_store::event::session_tool_projection::encode(projection);
            let proj_version = grapt_types::EventVersion::new(1).ok_or_else(|| OwnerError {
                reason: "tool projection version is invalid".into(),
            })?;
            EventStore::append_within(
                tx,
                grapt_store::AppendInput {
                    id: proj_id,
                    aggregate: AggregateId::Session(session.clone()),
                    writer,
                    kind_name: "session.tool.call.projected",
                    version: proj_version,
                    created_ms: self.created_ms,
                    data: &proj_data,
                },
                &mut [],
            )
            .map_err(write)?;
            if let Some(observer) = on_projected {
                observer();
            }
        }
        Ok(())
    }
}

impl<A: ArtifactStore + Send, S: CommittedFactSink> DurableAttemptOwner<'_, A, S> {
    // Validate and stamp before capture; the identity (and optional lens
    // projection) is published with its input in the caller's transaction,
    // before any local tool can start.
    pub(super) fn tool_identity(
        &self,
        call: &ToolCallId,
        wire_tool: &str,
        execution: grapt_types::ToolExecution,
    ) -> Result<Identity, OwnerError> {
        if grapt_provider::ToolName::new(wire_tool).is_none() {
            return Err(OwnerError {
                reason: "tool name exceeds its canonical input bound".into(),
            });
        }
        let (lens, canonical_name, emit_projection, on_projected) = match &self.call_projector {
            Some(projector) => {
                let (lens, canonical, emit) = projector.resolve(wire_tool);
                (Some(lens), canonical, emit, projector.on_projected.clone())
            }
            None => (None, wire_tool.to_owned(), false, None),
        };
        if grapt_provider::ToolName::new(canonical_name.as_str()).is_none() {
            return Err(OwnerError {
                reason: "projected canonical tool name exceeds its input bound".into(),
            });
        }
        let message = self.message().ok_or_else(|| OwnerError {
            reason: "tool input arrived before its assistant opening".into(),
        })?;
        let canonical =
            grapt_types::ToolDefinitionId::new(canonical_name.as_str()).ok_or_else(|| {
                OwnerError {
                    reason: "tool definition identity is invalid".into(),
                }
            })?;
        let fact = grapt_store::event::session_tool_identity::ToolInputIdentity {
            session: self.session.clone(),
            message: message.clone(),
            call: call.clone(),
            tool: canonical.clone(),
            execution,
        };
        let id = self.event_id()?;
        let now = self.now_ms();
        let version = grapt_types::EventVersion::new(2).ok_or_else(|| OwnerError {
            reason: "tool identity version is invalid".into(),
        })?;
        let projection = if emit_projection {
            let lens = lens.ok_or_else(|| OwnerError {
                reason: "call projector disappeared during tool identity stamping".into(),
            })?;
            let wire = grapt_types::ToolDefinitionId::new(wire_tool).ok_or_else(|| OwnerError {
                reason: "wire tool definition identity is invalid".into(),
            })?;
            Some((
                self.event_id()?,
                grapt_store::event::session_tool_projection::ToolCallProjection {
                    session: self.session.clone(),
                    message: message.clone(),
                    call: call.clone(),
                    lens,
                    wire_tool: wire,
                    canonical,
                },
                on_projected,
            ))
        } else {
            None
        };
        Ok(Identity {
            id,
            version,
            created_ms: now,
            fact,
            projection,
        })
    }
}
