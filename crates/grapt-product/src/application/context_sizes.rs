//! What fills one Session's context, in stored bytes: a read-only projection
//! of its durable history. It resamples no file, writes nothing, and answers
//! with sizes and instruction key names, never with a value.
//!
//! A byte is not a token. Token counts appear only as the newest response's
//! provider reported them, and a model's limit only as its catalog states it.

use std::collections::HashSet;

use grapt_api::wire::{
    ApplicationFuture, SessionContextInspectionDto, SessionLookupApplicationError,
};
use grapt_engine::continuation::{mail, retained, rows, structural, user_shell};
use grapt_session::inbox::{operation_mail, user_image_references};
use grapt_session::instruction::InstructionService;
use grapt_session::{AssistantMessage, SessionHistoryStore, MAX_HISTORY_DATA_BYTES};
use grapt_session::{SessionRecord, MAX_HISTORY_ROWS};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::history_visibility::HistoryVisibility;
use grapt_store::session_event_queries::{scoped_terminals, Scope};
use grapt_store::EventStore;
use grapt_types::{
    CompactionSummary, ContentKind, EventSeq, RecordedAttemptUsage, SessionId, ToolTerminalOutcome,
};
use serde_json::{json, Value};

use super::application_read::ApplicationRead;
use super::context::{projected_record, refused, require_instruction_read};
use super::support::decode;
use super::ServerApplication;
use crate::providers::model_inventory;

/// The one key `instructions/inspect` shows the value of.
const PUBLIC_KEY: &str = "core/instructions";
/// The most one input's stored metadata may hold to be read for its images.
const MAX_INPUT_METADATA_BYTES: usize = 64 * 1024;
/// Past every durable sequence.
const END: u64 = i64::MAX as u64;

type Refusal = SessionLookupApplicationError;

pub(crate) fn inspect(
    application: &ServerApplication,
    session: SessionId,
) -> ApplicationFuture<SessionContextInspectionDto, Refusal> {
    application.read_projection(
        move |read| {
            require_instruction_read(read, &session)?;
            let record = projected_record(read, &session)?;
            let model = model(read, &record);
            let inbox = read.inbox();
            let store = inbox.store();
            let current = InstructionService::current(store, &session).map_err(refused)?;
            crate::instructions::warn_skipped(&current.skipped);
            let captured = current.values.is_some();
            let mut instruction_bytes = 0u64;
            let mut instructions = Vec::new();
            for entry in current.values.into_iter().flatten() {
                let (key, bytes) = (entry.key.as_str(), size(entry.value.len()));
                instruction_bytes = instruction_bytes.saturating_add(bytes);
                instructions.push(json!({
                    "key": key, "bytes": bytes, "withheld": key != PUBLIC_KEY
                }));
            }
            let artifacts = read.app().executor.artifacts();
            let (sizes, tokens) = Sizes::read(store, artifacts, &session)?;
            decode(json!({
                "model": model,
                "captured": captured,
                "instructions": instructions,
                "parts": sizes.parts(instruction_bytes),
                "tokens": tokens,
            }))
            .map_err(refused)
        },
        |_| SessionLookupApplicationError::Unavailable,
    )
}

fn size(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// The model the Session's next turn runs, chosen as execution chooses it,
/// and the context limit its catalog row states. What is not known is null.
fn model(read: &ApplicationRead<'_, '_>, record: &SessionRecord) -> Value {
    let app = read.app();
    let snapshot = app.providers.snapshot();
    let catalog = &snapshot.catalog;
    let pinned = match &record.model {
        Some(_) => None,
        None => agent_model(app, record),
    };
    let selected = match &snapshot.live {
        Some(live) => live.session_selection(record.model.as_ref(), pinned.as_ref(), &|| {
            super::selection::history_began(read.inbox().store(), &record.session)
        }),
        None => record
            .model
            .clone()
            .or(pinned)
            .unwrap_or_else(|| json!({"providerID": catalog.provider, "id": catalog.model})),
    };
    let selected = model_inventory::resolve(catalog, &selected).unwrap_or(selected);
    let named = |field: &str| selected[field].as_str().filter(|name| !name.is_empty());
    let (provider, id) = (named("providerID"), named("id"));
    let context = catalog.inventory.as_ref().and_then(|inventory| {
        let row = inventory.available().iter().find(|row| {
            Some(row.provider().as_str()) == provider && Some(row.id().as_str()) == id
        })?;
        row.context()
    });
    json!({"providerID": provider, "modelID": id, "limit": {"context": context}})
}

/// The model the Session's agent pins. An unreadable definition pins none
/// here; running it is what refuses it, by name.
fn agent_model(application: &ServerApplication, record: &SessionRecord) -> Option<Value> {
    crate::agent_definitions::Catalog::read(
        application.plugins.service_root(),
        std::path::Path::new(record.placement.directory()),
    )
    .ok()?
    .selected_for(
        record.agent.as_deref().unwrap_or("default"),
        record.parent.is_some(),
    )
    .ok()??
    .model()
    .ok()?
}

/// Stored bytes of the history a request draws on, by what they are.
#[derive(Debug, Default)]
struct Sizes {
    conversation: u64,
    tool_results: u64,
    images: u64,
    image_count: u64,
    summary: u64,
    opaque: u64,
}

/// A half-open stretch of durable history.
type Window = (EventSeq, EventSeq);

impl Sizes {
    /// Measure what the newest visible compaction left, and the counts the
    /// newest response since it reported. Every read is bounded: history past
    /// a bound refuses, since a partial sum would read as the whole.
    fn read(
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
    ) -> Result<(Self, Value), Refusal> {
        let mut sizes = Self::default();
        let cut = retained::visible_cut(store, artifacts, session).map_err(refused)?;
        let mut from = EventSeq::new(0);
        if let Some(cut) = cut {
            from = cut.from;
            match &cut.summary {
                CompactionSummary::ClientReadable { artifact } => sizes.summary = artifact.length(),
                CompactionSummary::ProviderBound { artifact, .. } => {
                    sizes.opaque = artifact.length();
                }
            }
            if let Some(until) = cut.preserved_prefix_until {
                sizes.add((EventSeq::new(0), until), store, artifacts, session)?;
            }
        }
        let messages = sizes.add((from, EventSeq::new(END)), store, artifacts, session)?;
        let newest = messages.iter().rev().find(|held| !held.usage.is_empty());
        let tokens = match newest {
            Some(message) => tokens(&message.usage)?,
            None => Value::Null,
        };
        Ok((sizes, tokens))
    }

    fn add(
        &mut self,
        window: Window,
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
    ) -> Result<Vec<AssistantMessage>, Refusal> {
        let messages = SessionHistoryStore::over(store)
            .fold_window_from_bounded(
                session,
                window.0,
                window.1,
                MAX_HISTORY_ROWS,
                MAX_HISTORY_DATA_BYTES,
            )
            .and_then(|history| Ok(history.messages()?))
            .map_err(refused)?;
        for held in messages.iter().filter_map(|held| held.content.as_ref()) {
            for item in held.items() {
                let bytes = item.item.payload().length();
                let part = match item.item.kind() {
                    ContentKind::Text | ContentKind::Reasoning => &mut self.conversation,
                    ContentKind::Tool { .. } => &mut self.tool_results,
                    ContentKind::Opaque => &mut self.opaque,
                };
                *part = part.saturating_add(bytes);
            }
        }
        self.add_inputs(window, store, session)?;
        self.add_delivered(window, store, session)?;
        self.add_outputs(window, store, artifacts, session)?;
        Ok(messages)
    }

    /// Promoted inputs, a person's and Grapt's own, and a person's images.
    fn add_inputs(
        &mut self,
        (from, until): Window,
        store: &EventStore,
        session: &SessionId,
    ) -> Result<(), Refusal> {
        let connection = store.connection();
        let visible = HistoryVisibility::read(connection, session)
            .map_err(refused)?
            .sql("seq");
        let mut statement = connection
            .prepare(&format!(
                "SELECT length(CAST(text AS BLOB)), type = 'user' AND metadata_json IS NOT NULL,
                 CASE WHEN length(CAST(metadata_json AS BLOB)) <= {MAX_INPUT_METADATA_BYTES}
                      THEN metadata_json END
                 FROM session_message WHERE session_id = ?1 AND type IN ('user', 'synthetic')
                 AND {visible} AND seq >= ?2 AND seq < ?3 ORDER BY seq LIMIT ?4"
            ))
            .map_err(refused)?;
        let (from, until) = (signed(from.value()), signed(until.value()));
        let probe = signed(size(rows::MAX_CONTINUATION_ROWS.saturating_add(1)));
        let inputs = statement
            .query_map((session.as_str(), from, until, probe), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(refused)?;
        for (index, input) in inputs.enumerate() {
            if index == rows::MAX_CONTINUATION_ROWS {
                return Err(refused(
                    "the Session has more inputs than one read measures",
                ));
            }
            let (text, described, metadata) = input.map_err(refused)?;
            self.conversation = self.conversation.saturating_add(text.unsigned_abs());
            if !described {
                continue;
            }
            let metadata = metadata.ok_or_else(|| {
                refused("an input's metadata is past the bound one read measures")
            })?;
            let metadata: Value = serde_json::from_str(&metadata).map_err(refused)?;
            for image in user_image_references(Some(&metadata)).map_err(refused)? {
                self.add_image(image.length());
            }
        }
        Ok(())
    }

    fn add_image(&mut self, bytes: u64) {
        self.images = self.images.saturating_add(bytes);
        self.image_count = self.image_count.saturating_add(1);
    }

    /// Delivered mail and a person's direct shell commands, as a turn reads them.
    fn add_delivered(
        &mut self,
        (from, until): Window,
        store: &EventStore,
        session: &SessionId,
    ) -> Result<(), Refusal> {
        let (since, end) = (Some(from), Some(until));
        let mail = mail::rows(store, session, since, end, END).map_err(refused)?;
        let shell =
            user_shell::rows(store.connection(), session, since, end, END).map_err(refused)?;
        for (_, item) in mail.iter().chain(&shell) {
            let bytes = size(rows::context_item_text_bytes(item));
            self.conversation = self.conversation.saturating_add(bytes);
        }
        let presented =
            operation_mail::presented_rows_classified(store, session, since, end, END, None)
                .map_err(refused)?;
        for (_, text) in presented {
            self.conversation = self.conversation.saturating_add(size(text.len()));
        }
        Ok(())
    }

    /// What the model's own calls returned. A call nested in another one
    /// reached the model only through that one's output.
    fn add_outputs(
        &mut self,
        (from, until): Window,
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
    ) -> Result<(), Refusal> {
        let terminals = scoped_terminals(
            store,
            session,
            Some(from),
            Some(until),
            Scope::Model(None),
            rows::MAX_CONTINUATION_ROWS,
        )
        .map_err(refused)?;
        let images = image_readers(store, session, (from, until))?;
        for held in terminals {
            let StoredTerminal::Readable(fact) = held.terminal else {
                continue;
            };
            let (output, completed) = match fact.outcome() {
                ToolTerminalOutcome::Completed { output } => (output.as_ref(), true),
                ToolTerminalOutcome::Failed { detail, .. } => (detail.as_ref(), false),
                _ => (None, false),
            };
            let Some(output) = output else {
                continue;
            };
            let bytes = output.reference().length();
            if completed
                && images.contains(fact.call().as_str())
                && structural::is_image_receipt_artifact(
                    artifacts,
                    output,
                    grapt_provider::MAX_CODEX_TOOL_TEXT_BYTES,
                )
            {
                self.add_image(bytes);
            } else {
                self.tool_results = self.tool_results.saturating_add(bytes);
            }
        }
        Ok(())
    }

    fn parts(&self, instructions: u64) -> Value {
        let total = [
            self.conversation,
            self.tool_results,
            self.images,
            self.summary,
            self.opaque,
        ]
        .into_iter()
        .fold(instructions, u64::saturating_add);
        json!({
            "instructionsBytes": instructions,
            "conversationBytes": self.conversation,
            "toolResultsBytes": self.tool_results,
            "imageBytes": self.images,
            "imageCount": self.image_count,
            "summaryBytes": self.summary,
            "opaqueBytes": self.opaque,
            "totalBytes": total,
        })
    }
}

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The calls of Grapt's own tools whose output can be an image.
fn image_readers(
    store: &EventStore,
    session: &SessionId,
    (from, until): Window,
) -> Result<HashSet<String>, Refusal> {
    let mut statement = store
        .connection()
        .prepare(
            "SELECT json_extract(data, '$.callID') FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1
               AND type = 'session.tool.input.started.2' AND seq >= ?2 AND seq < ?3
               AND CASE WHEN json_valid(data) THEN json_type(data, '$.callID') = 'text'
                        AND json_extract(data, '$.execution') = 'local'
                        AND json_extract(data, '$.name') IN ('view_image', 'read')
                   ELSE 0 END
             LIMIT ?4",
        )
        .map_err(refused)?;
    let (from, until) = (signed(from.value()), signed(until.value()));
    let limit = signed(size(MAX_HISTORY_ROWS));
    let calls = statement
        .query_map((session.as_str(), from, until, limit), |row| row.get(0))
        .map_err(refused)?;
    calls.collect::<Result<_, _>>().map_err(refused)
}

/// The counts one response's provider reported, the names a Session's own
/// `tokens` use: `input` is what no cache served. One left out stays null,
/// and a response whose every count was left out reported none.
fn tokens(usage: &[RecordedAttemptUsage]) -> Result<Value, Refusal> {
    let usage = grapt_types::usage::reconcile_recorded_usage(usage).map_err(refused)?;
    let counts = [
        ("input", usage.input_fresh()),
        ("output", usage.output()),
        ("cacheRead", usage.cache_read()),
        ("cacheWrite", usage.cache_write()),
        ("total", usage.total()),
    ]
    .map(|(name, field)| (name, field.map(|field| field.count().value())));
    if counts.iter().all(|(_, count)| count.is_none()) {
        return Ok(Value::Null);
    }
    Ok(counts
        .into_iter()
        .map(|(name, count)| (name.to_owned(), json!(count)))
        .collect::<serde_json::Map<_, _>>()
        .into())
}
