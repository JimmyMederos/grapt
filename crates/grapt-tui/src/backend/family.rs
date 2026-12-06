//! Last-request context and durable completion for the bounded family presentation.
//!
//! A member's preview is read off the protocol loop: `refresh` names at most
//! one read, the host sends it on its read worker, and `settle` applies the
//! answer. Publishing a view never waits on the service, and a preview never
//! touches the stream or a pending resume.
use grapt_client::{
    wire::{SessionWireId, Spelled},
    Client, ClientError, PreparedPreview, SessionSummary, TransportError, WireResponse,
};
use std::collections::BTreeMap;

pub use crate::ids::{Context, Preview};

struct Entry {
    aggregate: Option<u64>,
    updated: Option<u64>,
    activity: Option<grapt_client::client::SessionActivity>,
    outcome: Option<grapt_client::Outcome>,
    context: Option<u64>,
    error: Option<String>,
}

/// The member a preview read was asked for, and its row's facts then: the
/// entry it settles is current only while those still hold.
struct Reading {
    session: SessionWireId,
    aggregate: Option<u64>,
    updated: Option<u64>,
    activity: Option<grapt_client::client::SessionActivity>,
}

#[derive(Default)]
pub(super) struct Family {
    entries: BTreeMap<SessionWireId, Entry>,
    previews: Vec<Preview>,
    reading: Option<Reading>,
}

impl Family {
    pub fn take_previews(&mut self) -> Vec<Preview> {
        std::mem::take(&mut self.previews)
    }

    /// Refresh the selected member's entry and name the next member preview
    /// to read, unless one is already out. Catalog or live activity changes
    /// invalidate a cached report.
    pub fn refresh<C: grapt_client::Connection>(
        &mut self,
        client: &Client<C>,
    ) -> Option<PreparedPreview> {
        let Some(selected) = client.selected().cloned() else {
            self.entries.clear();
            return None;
        };
        let root = client
            .sessions()
            .iter()
            .find(|row| row.id == selected)
            .and_then(|row| row.parent.clone())
            .unwrap_or_else(|| selected.clone());
        let mut members: Vec<_> = client
            .sessions()
            .iter()
            .filter(|row| row.id == root || row.parent.as_ref() == Some(&root))
            .cloned()
            .collect();
        members.sort_by_key(|row| {
            (
                row.id != selected && row.id != root,
                std::cmp::Reverse(row.detail.created_ms),
            )
        });
        members.truncate(client.bounds().max_retained_sessions);
        self.entries
            .retain(|id, _| members.iter().any(|row| &row.id == id));
        if let Some(view) = client.view() {
            let aggregate = members
                .iter()
                .find(|row| row.id == selected)
                .and_then(|row| row.detail.context_tokens);
            self.entries.insert(
                selected.clone(),
                Entry {
                    aggregate,
                    updated: members
                        .iter()
                        .find(|row| row.id == selected)
                        .and_then(|row| row.detail.updated_ms),
                    activity: client.observed_activity(&selected),
                    outcome: outcome(view),
                    context: view.cache.latest.context,
                    error: None,
                },
            );
        }
        if self.reading.is_some() {
            return None;
        }
        let row = members.iter().find(|row| {
            row.id != selected
                && self
                    .entries
                    .get(&row.id)
                    .is_none_or(|entry| !entry.current(client, row))
        })?;
        self.reading = Some(Reading {
            session: row.id.clone(),
            aggregate: row.detail.context_tokens,
            updated: row.detail.updated_ms,
            activity: client.observed_activity(&row.id),
        });
        match client.prepare_recent_view(&row.id) {
            Ok(prepared) => Some(prepared),
            Err(error) => {
                self.unsent(&error);
                None
            }
        }
    }

    /// The named preview was never sent: its member reports why.
    pub fn unsent(&mut self, error: &ClientError) {
        if let Some(reading) = self.reading.take() {
            self.record(reading, None, Some(error.to_string()));
        }
    }

    /// Apply a preview's answer. No answer (one from a replaced attachment)
    /// settles nothing, so the next refresh asks again. Whether to publish.
    pub fn settle<C: grapt_client::Connection>(
        &mut self,
        client: &Client<C>,
        prepared: PreparedPreview,
        answer: Option<Result<WireResponse, TransportError>>,
    ) -> bool {
        let Some(reading) = self.reading.take() else {
            return false;
        };
        let Some(answer) = answer.filter(|_| &reading.session == prepared.session()) else {
            return true;
        };
        // An unavailable report stays unknown; aggregate input is never a fallback.
        match client.accept_recent_view(prepared, answer) {
            Ok(view) => {
                let session = reading.session.clone();
                self.record(reading, Some(&view), None);
                self.previews.push(Preview {
                    session,
                    rows: view.slices,
                });
            }
            Err(error) => self.record(reading, None, Some(error.to_string())),
        }
        true
    }

    fn record(
        &mut self,
        reading: Reading,
        view: Option<&grapt_client::SessionView>,
        error: Option<String>,
    ) {
        self.entries.insert(
            reading.session,
            Entry {
                aggregate: reading.aggregate,
                updated: reading.updated,
                activity: reading.activity,
                outcome: view.and_then(outcome),
                context: view.and_then(|view| view.cache.latest.context),
                error,
            },
        );
    }

    /// Completion is a durable history fact; idle and reconnect silence are not.
    pub fn status<C: grapt_client::Connection>(
        &self,
        client: &Client<C>,
        row: &SessionSummary,
    ) -> String {
        if client
            .permissions()
            .iter()
            .any(|ask| ask.session_id == row.id)
        {
            return "waiting for permission".into();
        }
        if client.selected() == Some(&row.id) && !client.forms().is_empty() {
            return "waiting for question".into();
        }
        let live = super::sessions::status(client, &row.id);
        if !matches!(live.as_str(), "idle" | "unreported" | "succeeded") {
            return live;
        }
        self.entries
            .get(&row.id)
            .filter(|entry| entry.current(client, row))
            .and_then(|entry| entry.outcome.as_ref())
            .map_or(live, |outcome| match outcome {
                grapt_client::Outcome::Succeeded => "completed".into(),
                grapt_client::Outcome::Failed => "failed".into(),
                grapt_client::Outcome::Interrupted => "interrupted".into(),
            })
    }

    pub fn context<C: grapt_client::Connection>(
        &self,
        client: &Client<C>,
        row: &SessionSummary,
    ) -> Context {
        let Some(entry) = self.entries.get(&row.id) else {
            return Context::default();
        };
        let model = row
            .detail
            .model
            .as_deref()
            .map(|model| model.split('#').next().unwrap_or(model));
        let capacity = model.and_then(|model| {
            let (provider, id) = model.split_once('/')?;
            client
                .models()
                .iter()
                .find(|candidate| {
                    candidate.provider_id.spelled() == provider && candidate.id.spelled() == id
                })
                .and_then(|model| model.context_window)
        });
        Context {
            used: entry.context,
            error: entry.error.clone(),
            capacity,
        }
    }
}

impl Entry {
    fn current<C: grapt_client::Connection>(
        &self,
        client: &Client<C>,
        row: &SessionSummary,
    ) -> bool {
        self.aggregate == row.detail.context_tokens
            && self.updated == row.detail.updated_ms
            && self.activity == client.observed_activity(&row.id)
    }
}

fn outcome(view: &grapt_client::SessionView) -> Option<grapt_client::Outcome> {
    match &view.execution {
        grapt_client::ExecutionState::Settled { outcome, .. } => Some(outcome.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
