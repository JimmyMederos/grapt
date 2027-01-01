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
use grapt_engine::continuation::{retained, rows, structural, user_shell};
use grapt_runtime::mailbox::presentation::render_notification;
use grapt_session::inbox::{operation_mail, user_image_references};
use grapt_session::instruction::InstructionService;
use grapt_session::shell;
use grapt_session::{AssistantMessage, SessionHistoryStore, MAX_HISTORY_DATA_BYTES};
use grapt_session::{SessionRecord, MAX_HISTORY_ROWS};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::event::mail_presented::{MailPresented, MAX_PRESENTATION_BYTES};
use grapt_store::event::session_message::{self, AssistantSelection};
use grapt_store::event::session_tool_terminal::{StoredTerminal, MAX_STORED_TERMINAL_BYTES};
use grapt_store::event::{session_tool_identity, session_tool_nested};
use grapt_store::history_visibility::HistoryVisibility;
use grapt_store::session_event_queries::{scoped_terminals, Scope};
use grapt_store::{EventStore, RemoteMailboxScope};
use grapt_types::{
    CompactionSummary, ContentKind, EventSeq, RecordedAttemptUsage, SessionId, ToolExecution,
    ToolTerminalOutcome, UsageProvenance,
};
use rusqlite::OptionalExtension as _;
use serde_json::{json, Value};

use super::application_read::ApplicationRead;
use super::context::{projected_record, refused, require_instruction_read};
use super::selection::composed_agent_ids;
use super::support::decode;
use super::ServerApplication;
use crate::providers::model_inventory;

/// The one key `instructions/inspect` shows the value of.
const PUBLIC_KEY: &str = "core/instructions";
/// The most one input's stored metadata may hold to be read for its images.
const MAX_INPUT_METADATA_BYTES: usize = 64 * 1024;
/// The most one fact about a call or an answer's opening may hold: a few
/// identities and a reference to what it stored.
const MAX_CALL_BYTES: usize = MAX_STORED_TERMINAL_BYTES;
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
            let model = model(read, &record)?;
            let inbox = read.inbox();
            let store = inbox.store();
            let current = InstructionService::current_sizes(store, &session).map_err(refused)?;
            let captured = current.is_some();
            let mut instruction_bytes = 0u64;
            let mut instructions = Vec::new();
            for (key, bytes) in current.into_iter().flatten() {
                let key = key.as_str();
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

/// The model the Session's next turn runs, as far as its durable history and
/// the running service's own catalog establish it, and the context limit that
/// catalog states. No file is read, and what is not known is null.
fn model(read: &ApplicationRead<'_, '_>, record: &SessionRecord) -> Result<Value, Refusal> {
    let snapshot = read.app().providers.snapshot();
    let catalog = &snapshot.catalog;
    let agent = record.agent.as_deref().unwrap_or("default");
    let selected = if record.model.is_some() || composed_agent_ids().any(|id| id == agent) {
        // Saved, or what the service is configured with: an agent Grapt
        // composes itself pins no model of its own.
        Some(match &snapshot.live {
            Some(live) => live.session_selection(record.model.as_ref(), None, &|| {
                super::selection::history_began(read.inbox().store(), &record.session)
            }),
            None => record
                .model
                .clone()
                .unwrap_or_else(|| json!({"providerID": catalog.provider, "id": catalog.model})),
        })
    } else {
        // A file may define any other agent, and may pin its model. What is
        // recorded is the model that agent's newest answer ran on.
        newest_selection(read.inbox().store(), &record.session)?
            .filter(|ran| ran.agent().as_str() == agent)
            .map(|ran| json!({"providerID": ran.provider().as_str(), "id": ran.model().as_str()}))
    };
    let selected = selected.map(|model| model_inventory::resolve(catalog, &model).unwrap_or(model));
    let named = |field: &str| {
        let named = selected.as_ref()?[field].as_str();
        named.filter(|name| !name.is_empty())
    };
    let established = named("providerID").zip(named("id"));
    let context = established.and_then(|(provider, id)| {
        let mut rows = catalog.inventory.as_ref()?.available().iter();
        rows.find(|row| row.provider().as_str() == provider && row.id().as_str() == id)?
            .context()
    });
    let (provider, id) = established.unzip();
    Ok(json!({"providerID": provider, "modelID": id, "limit": {"context": context}}))
}

/// What the newest visible answer ran on, when it was recorded.
fn newest_selection(
    store: &EventStore,
    session: &SessionId,
) -> Result<Option<AssistantSelection>, Refusal> {
    let visible = HistoryVisibility::read(store.connection(), session)
        .map_err(refused)?
        .sql("seq");
    let opened: Option<(String, Option<String>)> = store
        .connection()
        .query_row(
            &format!(
                "SELECT type, CASE WHEN typeof(data) = 'text'
                   AND length(CAST(data AS BLOB)) <= {MAX_CALL_BYTES} THEN data END
                 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND type IN ('session.assistant-message.opened.1',
                              'session.assistant-message.opened.2')
                 AND {visible} ORDER BY seq DESC LIMIT 1"
            ),
            [session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(refused)?;
    let Some((kind, data)) = opened else {
        return Ok(None);
    };
    if kind == "session.assistant-message.opened.1" {
        return Ok(None);
    }
    let data = data.ok_or_else(|| refused("the newest answer's opening cannot be read"))?;
    let data: Value = serde_json::from_str(&data).map_err(refused)?;
    let opened = session_message::decode_opened_v2(&data).map_err(refused)?;
    Ok(opened.selection().cloned())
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
        // The newest answer that settled, or is counted already. One that
        // reported nothing has no counts, whatever an older one had.
        let newest = messages
            .iter()
            .rev()
            .find(|held| held.terminal.is_some() || !held.usage.is_empty());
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
        let history = SessionHistoryStore::over(store)
            .fold_window_from_bounded(
                session,
                window.0,
                window.1,
                MAX_HISTORY_ROWS,
                MAX_HISTORY_DATA_BYTES,
            )
            .map_err(refused)?;
        if let Some(omission) = history.omissions().first() {
            return Err(refused(format!(
                "history is damaged: {} at {} cannot be read: {}",
                omission.kind, omission.seq, omission.detail
            )));
        }
        // From the start every item's message is in reach, hidden or not.
        if window.0.value() == 0 && history.orphaned_items() > 0 {
            return Err(refused("history is damaged: content names no message"));
        }
        let messages = history.messages().map_err(refused)?;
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
        let connection = store.connection();
        let window = (from, until);
        let mail = mail_bytes(store, session, window, rows::MAX_CONTINUATION_ROWS)?;
        self.conversation = self.conversation.saturating_add(mail);
        let commands = shell::records(connection, session, from.value(), Some(until.value()))
            .map_err(refused)?;
        if commands.omitted_at.is_some() {
            return Err(refused(
                "the Session has more direct shell commands than one read measures",
            ));
        }
        let shell = user_shell::rows(connection, session, since, end, END).map_err(refused)?;
        for (_, item) in &shell {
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
        refuse_damaged_calls(store, session, (from, until))?;
        let terminals = scoped_terminals(
            store,
            session,
            Some(from),
            Some(until),
            Scope::Model(None),
            rows::MAX_CONTINUATION_ROWS,
        )
        .map_err(refused)?;
        let images = image_readers(store, session, (from, until), MAX_HISTORY_ROWS)?;
        for held in terminals {
            let StoredTerminal::Readable(fact) = held.terminal else {
                return Err(refused(format!(
                    "history is damaged: the tool result at {} cannot be read",
                    held.seq
                )));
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

/// Facts of one kind, and what one read of them may hold.
struct Facts {
    /// The SQL that selects the kind, and the version this reads.
    selected: &'static str,
    kind: &'static str,
    most: usize,
    most_bytes: usize,
}

impl Facts {
    /// Give `each` every visible fact of the window in order. What a rewind
    /// hid is neither counted nor read. One that is not JSON of its size, is at
    /// no position, is of another version, or that `each` makes nothing of refuses the whole,
    /// as does one more than [`Self::most`].
    fn read(
        &self,
        store: &EventStore,
        session: &SessionId,
        (from, until): Window,
        mut each: impl FnMut(Value) -> Option<()>,
    ) -> Result<(), Refusal> {
        let visible = HistoryVisibility::read(store.connection(), session)
            .map_err(refused)?
            .sql("seq");
        let (selected, most_bytes) = (self.selected, self.most_bytes);
        let mut statement = store
            .connection()
            .prepare(&format!(
                "SELECT seq, type = ?5, CASE WHEN typeof(data) = 'text'
                     AND length(CAST(data AS BLOB)) <= {most_bytes} THEN data END FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND {selected}
                   AND {visible} AND (seq >= ?2 OR seq < 0) AND seq < ?3
                 ORDER BY seq LIMIT ?4"
            ))
            .map_err(refused)?;
        let window = (signed(from.value()), signed(until.value()));
        let probe = signed(size(self.most.saturating_add(1)));
        let bounds = (session.as_str(), window.0, window.1, probe, self.kind);
        let facts = statement
            .query_map(bounds, |row| {
                let (seq, known): (i64, bool) = (row.get(0)?, row.get(1)?);
                let data: Option<String> = row.get(2)?;
                Ok((seq, data.filter(|_| known && seq >= 0)))
            })
            .map_err(refused)?;
        for (index, fact) in facts.enumerate() {
            if index == self.most {
                return Err(refused(format!(
                    "the Session has more {} facts than one read measures",
                    self.kind
                )));
            }
            let (seq, data) = fact.map_err(refused)?;
            data.and_then(|data| serde_json::from_str(&data).ok())
                .and_then(&mut each)
                .ok_or_else(|| {
                    refused(format!(
                        "history is damaged: {} at {seq} cannot be read",
                        self.kind
                    ))
                })?;
        }
        Ok(())
    }
}

/// What the visible mail of a window put in the conversation, out of at most
/// `most` captures, as a turn's request shows each.
fn mail_bytes(
    store: &EventStore,
    session: &SessionId,
    window: Window,
    most: usize,
) -> Result<u64, Refusal> {
    let captures = Facts {
        selected: "type LIKE 'session.mail.presented.%'",
        kind: "session.mail.presented.1",
        most,
        most_bytes: MAX_PRESENTATION_BYTES,
    };
    let mut total = 0u64;
    captures.read(store, session, window, |capture| {
        let capture = MailPresented::decode(&capture).ok()?;
        let scope = RemoteMailboxScope {
            projects: capture.projects.clone(),
            principal: capture.principal.clone(),
            recipient: capture.recipient.clone(),
        };
        let records = store.remote_mail_presentation(&scope, &capture).ok()?;
        // One message of them all, a newline between each and the next.
        total = total.saturating_add(size(records.len().saturating_sub(1)));
        for record in &records {
            total = total.saturating_add(size(render_notification(record).ok()?.len()));
        }
        Some(())
    })?;
    Ok(total)
}

/// Refuse a stretch holding a tool result that is not JSON of its size, which
/// the scoped read leaves out, or a nested call's start that does not say
/// whose it is, whose result that read would take for the model's own.
fn refuse_damaged_calls(
    store: &EventStore,
    session: &SessionId,
    window: Window,
) -> Result<(), Refusal> {
    for (selected, kind) in [
        (
            "type = 'session.tool.terminal.1'",
            "session.tool.terminal.1",
        ),
        (
            "type = 'session.tool.nested.started.1'",
            "session.tool.nested.started.1",
        ),
    ] {
        let calls = Facts {
            selected,
            kind,
            most: MAX_HISTORY_ROWS,
            most_bytes: MAX_CALL_BYTES,
        };
        let nested = kind == "session.tool.nested.started.1";
        calls.read(store, session, window, |call| {
            (!nested || session_tool_nested::decode(&call).is_ok()).then_some(())
        })?;
    }
    Ok(())
}

/// The visible calls of Grapt's own tools whose output can be an image, out of
/// at most `most` calls.
fn image_readers(
    store: &EventStore,
    session: &SessionId,
    window: Window,
    most: usize,
) -> Result<HashSet<String>, Refusal> {
    let calls = Facts {
        selected: "type = 'session.tool.input.started.2'",
        kind: "session.tool.input.started.2",
        most,
        most_bytes: MAX_CALL_BYTES,
    };
    let mut readers = HashSet::new();
    calls.read(store, session, window, |call| {
        let call = session_tool_identity::decode(2, &call).ok()?;
        let reads = matches!(call.tool.as_str(), "view_image" | "read");
        if reads && call.execution == ToolExecution::Local {
            readers.insert(call.call.as_str().to_owned());
        }
        Some(())
    })?;
    Ok(readers)
}

/// The counts one response's provider reported, the names a Session's own
/// `tokens` use: `input` is what no cache served. One left out stays null, as
/// does one Grapt only estimated, and a response left with none reported none.
fn tokens(usage: &[RecordedAttemptUsage]) -> Result<Value, Refusal> {
    let usage = grapt_types::usage::reconcile_recorded_usage(usage).map_err(refused)?;
    let counts = [
        ("input", usage.input_fresh()),
        ("output", usage.output()),
        ("cacheRead", usage.cache_read()),
        ("cacheWrite", usage.cache_write()),
        ("total", usage.total()),
    ]
    .map(|(name, field)| {
        let counted = field.filter(|field| {
            !matches!(field.provenance(), UsageProvenance::HarnessEstimated { .. })
        });
        (name, counted.map(|field| field.count().value()))
    });
    if counts.iter().all(|(_, count)| count.is_none()) {
        return Ok(Value::Null);
    }
    Ok(counts
        .into_iter()
        .map(|(name, count)| (name.to_owned(), json!(count)))
        .collect::<serde_json::Map<_, _>>()
        .into())
}

#[cfg(test)]
mod tests;
