//! Typed selection survives refresh; navigation and engine effects have separate owners.
// Copyright 2025 OpenAI. Apache-2.0.
// Modified for server title search, profile pins and acknowledged row management.
mod pins;
mod render;
use crate::ids::Agent;
use crossterm::event::KeyCode;
use grapt_client::wire::SessionWireId;
use grapt_client::CatalogReach;
pub use pins::{Pins, PinsLoadError};
use ratatui_textarea::TextArea;
use std::time::Duration;

/// How long typing must pause before a query searches the service.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Rename { id: SessionWireId, title: String },
    Delete { id: SessionWireId },
}
/// Why a session search listed nothing to merge.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("Session search answered without rows")]
    NoRows,
    #[error("Closing; not sent")]
    Closing,
    #[error("{0}")]
    Client(#[from] grapt_client::ClientError),
}

/// Why a rename or delete was not confirmed.
#[derive(Debug, thiserror::Error)]
pub enum ManageError {
    #[error("Closing; not sent")]
    Closing,
    #[error("{0}")]
    Client(#[from] grapt_client::ClientError),
}
#[derive(Debug)]
pub struct Search {
    pub query: String,
    pub result: Result<Vec<Agent>, SearchError>,
    /// Whether the server stopped before it could list any match.
    pub reach: grapt_client::CatalogReach,
}
#[derive(Debug)]
pub enum Message {
    Search(Search),
    Unavailable {
        id: SessionWireId,
    },
    Managed {
        request: Request,
        result: Result<(), ManageError>,
        refresh_error: Option<grapt_client::ClientError>,
    },
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Group {
    #[default]
    Date,
    Directory,
}
enum Edit {
    Rename {
        id: SessionWireId,
        input: Box<TextArea<'static>>,
    },
    Delete {
        id: SessionWireId,
    },
}
pub struct Picker {
    query: String,
    selected: Option<SessionWireId>,
    offset: usize,
    page: usize,
    group: Group,
    changed: Duration,
    requested: Option<String>,
    search: Option<Search>,
    edit: Option<Edit>,
    pending: Option<Request>,
}
impl Picker {
    pub fn new(agents: &[Agent]) -> Self {
        Self {
            query: String::new(),
            selected: agents
                .iter()
                .find(|a| a.current)
                .or_else(|| agents.first())
                .map(|a| a.row.id.clone()),
            offset: 0,
            page: 10,
            group: Group::Date,
            changed: Duration::ZERO,
            requested: None,
            search: None,
            edit: None,
            pending: None,
        }
    }
    pub fn editing(&self) -> bool {
        self.edit.is_some() || self.pending.is_some()
    }
    /// The rows a filter runs over: the server's matches when its search
    /// reached them, otherwise the cached catalog, so a failed or stalled
    /// search still shows and selects the matches already known.
    fn source<'a>(&'a self, agents: &'a [Agent]) -> &'a [Agent] {
        match &self.search {
            Some(Search {
                query,
                result: Ok(rows),
                reach: CatalogReach::Read,
            }) if query == &self.query => rows,
            _ => agents,
        }
    }
    fn entries<'a>(&'a self, agents: &'a [Agent], pins: &Pins) -> Vec<&'a Agent> {
        let query = self.query.to_lowercase();
        let mut rows: Vec<_> = self
            .source(agents)
            .iter()
            .filter(|a| a.row.title.to_lowercase().contains(&query))
            .collect();
        rows.sort_by(|a, b| {
            let pin = |a: &Agent| pins.position(&a.row.id).unwrap_or(usize::MAX);
            pin(a)
                .cmp(&pin(b))
                .then_with(|| match self.group {
                    Group::Directory => a.row.detail.directory.cmp(&b.row.detail.directory),
                    Group::Date => std::cmp::Ordering::Equal,
                })
                .then_with(|| b.row.detail.updated_ms.cmp(&a.row.detail.updated_ms))
                .then_with(|| a.row.id.cmp(&b.row.id))
        });
        rows
    }
    pub fn selected<'a>(&'a self, agents: &'a [Agent], pins: &Pins) -> Option<&'a SessionWireId> {
        self.entries(agents, pins)
            .into_iter()
            .find(|a| Some(&a.row.id) == self.selected.as_ref())
            .map(|a| &a.row.id)
    }
    pub fn key(&mut self, key: KeyCode, agents: &[Agent], pins: &Pins) {
        match key {
            KeyCode::Char(ch) if !ch.is_control() => {
                self.insert(&ch.to_string(), agents, pins);
                return;
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.filtered(agents, pins);
                return;
            }
            _ => {}
        }
        let entries = self.entries(agents, pins);
        let current = entries
            .iter()
            .position(|a| Some(&a.row.id) == self.selected.as_ref())
            .unwrap_or(0);
        let last = entries.len().saturating_sub(1);
        let next = match key {
            KeyCode::Up => current.saturating_sub(1),
            KeyCode::Down => current.saturating_add(1).min(last),
            KeyCode::PageUp => current.saturating_sub(self.page),
            KeyCode::PageDown => current.saturating_add(self.page).min(last),
            KeyCode::Home => 0,
            KeyCode::End => last,
            _ => return,
        };
        self.selected = entries.get(next).map(|a| a.row.id.clone());
    }
    pub fn insert(&mut self, text: &str, agents: &[Agent], pins: &Pins) -> bool {
        if let Some(Edit::Rename { input, .. }) = &mut self.edit {
            let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
            let mut edited = input.clone();
            edited.insert_str(text);
            if edited.lines()[0].chars().count() > 100 {
                return false;
            }
            *input = edited;
            return true;
        }
        if self.edit.is_some() || self.pending.is_some() {
            return false;
        }
        if self.query.len().saturating_add(text.len()) > 256 {
            return false;
        }
        self.query
            .extend(text.chars().filter(|ch| !ch.is_control()));
        self.filtered(agents, pins);
        true
    }
    pub fn clear_filter(&mut self, agents: &[Agent], pins: &Pins) {
        self.query.clear();
        self.filtered(agents, pins);
    }
    pub(crate) fn query(&self) -> &str {
        &self.query
    }
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
    pub(crate) fn begin_pending(&mut self, request: Request) {
        self.pending = Some(request);
    }
    pub(crate) fn has_edit(&self) -> bool {
        self.edit.is_some()
    }
    pub(crate) fn cancel_edit(&mut self) -> bool {
        self.edit.take().is_some()
    }
    pub(crate) fn confirm_edit(&self) -> Option<Request> {
        match &self.edit {
            Some(Edit::Rename { id, input }) if !input.lines()[0].trim().is_empty() => {
                Some(Request::Rename {
                    id: id.clone(),
                    title: input.lines()[0].trim().to_owned(),
                })
            }
            Some(Edit::Delete { id }) => Some(Request::Delete { id: id.clone() }),
            _ => None,
        }
    }
    pub(crate) fn edit_key(&mut self, key: crossterm::event::KeyEvent) {
        if let Some(Edit::Rename { input, .. }) = &mut self.edit {
            if key.code != KeyCode::Enter {
                let mut edited = input.clone();
                edited.input(key);
                if edited.lines().len() == 1
                    && edited.lines()[0].chars().count() <= 100
                    && !edited.lines()[0].chars().any(char::is_control)
                {
                    *input = edited;
                }
            }
        }
    }
    pub(crate) fn toggle_group(&mut self) {
        self.group = match self.group {
            Group::Date => Group::Directory,
            Group::Directory => Group::Date,
        };
        self.offset = 0;
    }
    pub(crate) fn begin_rename(&mut self, id: SessionWireId, agents: &[Agent], pins: &Pins) {
        if let Some(row) = self
            .entries(agents, pins)
            .into_iter()
            .find(|a| a.row.id == id)
        {
            let mut input = TextArea::new(vec![row.row.title.clone()]);
            input.select_all();
            self.edit = Some(Edit::Rename {
                id,
                input: Box::new(input),
            });
        }
    }
    pub(crate) fn begin_delete(&mut self, id: SessionWireId) {
        self.edit = Some(Edit::Delete { id });
    }
    pub(crate) fn poll_search_with(
        &mut self,
        now: Duration,
        send_search: impl FnOnce(String) -> Result<(), crate::backend::SendError>,
    ) -> Result<(), crate::backend::SendError> {
        let Some(query) = self.search_due(now) else {
            return Ok(());
        };
        match send_search(query.clone()) {
            Ok(()) => {
                self.requested = Some(query);
                Ok(())
            }
            Err(error) => {
                self.changed = now;
                Err(error)
            }
        }
    }
    pub(crate) fn remove_unavailable(&mut self, id: &SessionWireId, agents: &[Agent], pins: &Pins) {
        if let Some(Search {
            result: Ok(rows), ..
        }) = &mut self.search
        {
            rows.retain(|row| &row.row.id != id);
        }
        self.filtered(agents, pins);
    }
    pub(crate) fn settle_managed(
        &mut self,
        request: &Request,
        ok: bool,
        agents: &[Agent],
        pins: &Pins,
    ) {
        if self.pending.as_ref() == Some(request) {
            self.pending = None;
            if ok {
                self.edit = None;
            }
        }
        // A successful deletion cannot remain in a retained search page.
        if ok {
            if let Some(Search {
                result: Ok(rows), ..
            }) = &mut self.search
            {
                match request {
                    Request::Delete { id } => rows.retain(|a| &a.row.id != id),
                    Request::Rename { .. } => {}
                }
            }
            if matches!(request, Request::Rename { .. }) {
                self.search = None;
                self.requested = None;
            }
            self.filtered(agents, pins);
        }
    }
    fn filtered(&mut self, agents: &[Agent], pins: &Pins) {
        let selected = self
            .entries(agents, pins)
            .into_iter()
            .find(|a| Some(&a.row.id) == self.selected.as_ref())
            .or_else(|| self.entries(agents, pins).first().copied())
            .map(|a| a.row.id.clone());
        self.selected = selected;
        self.offset = 0;
    }
    pub fn schedule(&mut self, now: Duration) {
        self.changed = now;
        if self.query.is_empty() {
            self.search = None;
            self.requested = None;
        }
    }
    fn search_due(&self, now: Duration) -> Option<String> {
        self.search_wait(now)
            .is_some_and(|wait| wait.is_zero())
            .then(|| self.query.clone())
    }
    /// How long until a typed query is due to search, while one waits; an
    /// idle loop wakes for it rather than for the next key.
    pub(crate) fn search_wait(&self, now: Duration) -> Option<Duration> {
        (!self.query.is_empty() && self.requested.as_ref() != Some(&self.query))
            .then(|| SEARCH_DEBOUNCE.saturating_sub(now.saturating_sub(self.changed)))
    }
    pub(crate) fn accept_search(&mut self, search: Search, agents: &[Agent], pins: &Pins) {
        if search.query == self.query {
            self.search = Some(search);
            self.filtered(agents, pins);
        }
    }
    /// What an empty list says: never "none" when the server stopped
    /// before it could list anything.
    fn empty_note(&self, catalog: CatalogReach) -> &'static str {
        let reach = if self.query.is_empty() {
            catalog
        } else {
            match &self.search {
                Some(search) if search.query == self.query => search.reach,
                _ => CatalogReach::Read,
            }
        };
        match (self.query.is_empty(), reach) {
            (true, CatalogReach::Read) => "No sessions available",
            (false, CatalogReach::Read) => "No matching sessions",
            (_, CatalogReach::Stalled) => "Sessions could not be read past damaged entries",
        }
    }
    fn search_hint(&self, catalog: CatalogReach) -> String {
        if self.query.is_empty() {
            return match catalog {
                CatalogReach::Read => "Search titles across saved sessions".into(),
                CatalogReach::Stalled => {
                    "Session list incomplete: damaged entries stopped the last read".into()
                }
            };
        }
        match &self.search {
            Some(Search {
                query,
                result: Err(error),
                ..
            }) if query == &self.query => format!(
                "Search unavailable: {} · local matches",
                crate::transcript::markdown::literal(&error.to_string())
            ),
            Some(Search {
                query,
                reach: CatalogReach::Stalled,
                ..
            }) if query == &self.query => {
                "Search incomplete: damaged entries stopped it · local matches".into()
            }
            Some(Search {
                query,
                result: Ok(rows),
                ..
            }) if query == &self.query => {
                format!("Server results · {} matches (first page)", rows.len())
            }
            _ => "Searching… · showing local matches".into(),
        }
    }
}
#[cfg(test)]
mod tests;
