//! Which Sessions a held connection serves.
//!
//! Configured servers belong to a folder and every Session in it shares one
//! connection. A server registered at runtime for one Session speaks with that
//! client's identity, so only that Session may see or call it: while it has
//! one, the Session's connections are held under its own key.
use super::{Declaration, McpRegistry};
use grapt_types::{path::directory_key, SessionId};
use std::collections::BTreeMap;

const SESSION: &str = "session";

/// The key of the connections shared by a folder's Sessions.
pub fn folder_key(directory: &str) -> String {
    directory_key(directory)
}

/// The key of the connections only `session` uses, at the revision of the
/// configuration bound to it, if any.
pub fn session_key(session: &SessionId, revision: Option<u64>, directory: &str) -> String {
    let revision = revision.map_or_else(String::new, |revision| revision.to_string());
    format!(
        "{SESSION}:{session}:{revision}:{}",
        directory_key(directory)
    )
}

/// A [`session_key`] read back. A folder key is absolute, so it never parses.
struct SessionKey<'a> {
    session: &'a str,
    /// The shared folder this Session also draws from; `None` when bound
    /// configuration replaces what the folder declares.
    folder: Option<&'a str>,
}

impl<'a> SessionKey<'a> {
    fn parse(key: &'a str) -> Option<Self> {
        let mut parts = key.splitn(4, ':');
        let (scheme, session) = (parts.next()?, parts.next()?);
        let (revision, folder) = (parts.next()?, parts.next()?);
        (scheme == SESSION).then_some(Self {
            session,
            folder: revision.is_empty().then_some(folder),
        })
    }
}

/// Declarations admitted through ordinary `mcp.add`, by who they were added
/// for. Kept apart from the evictable connections, so releasing an idle
/// location cannot erase a registration its client still counts on.
#[derive(Debug, Default)]
pub(super) struct RuntimeServers {
    folders: BTreeMap<String, BTreeMap<String, Declaration>>,
    sessions: BTreeMap<String, BTreeMap<String, Declaration>>,
}

impl RuntimeServers {
    /// What is registered for `key`: a Session's own servers win over the
    /// folder's of the same name.
    pub(super) fn at(&self, key: &str) -> BTreeMap<String, Declaration> {
        let folder = |key: &str| self.folders.get(key).cloned().unwrap_or_default();
        let Some(owner) = SessionKey::parse(key) else {
            return folder(key);
        };
        let mut servers = owner.folder.map(folder).unwrap_or_default();
        servers.extend(
            self.sessions
                .get(owner.session)
                .cloned()
                .unwrap_or_default(),
        );
        servers
    }

    /// Record a declaration, and say whether it changed what was there;
    /// `None` when the aggregate bound refuses another.
    pub(super) fn insert(
        &mut self,
        key: &str,
        name: &str,
        declaration: Declaration,
    ) -> Option<bool> {
        let owners = self.folders.values().chain(self.sessions.values());
        let count = owners.map(BTreeMap::len).sum::<usize>();
        let (owners, owner) = match SessionKey::parse(key) {
            Some(key) => (&mut self.sessions, key.session),
            None => (&mut self.folders, key),
        };
        let existing = owners.get(owner).and_then(|servers| servers.get(name));
        if existing.is_none() && count >= super::MAX_RUNTIME_SERVERS {
            return None;
        }
        let changed = existing != Some(&declaration);
        owners
            .entry(owner.to_owned())
            .or_default()
            .insert(name.to_owned(), declaration);
        Some(changed)
    }
}

impl McpRegistry {
    /// The key `session` in `directory` stores and finds its connections
    /// under: its own once it has bound configuration or runtime servers,
    /// otherwise the folder's.
    pub fn session_location(
        &self,
        session: &SessionId,
        revision: Option<u64>,
        directory: &str,
    ) -> String {
        let own = |runtime: &RuntimeServers| runtime.sessions.contains_key(session.as_str());
        if revision.is_some() || own(&self.runtime.borrow()) {
            session_key(session, revision, directory)
        } else {
            folder_key(directory)
        }
    }

    fn withdraw(&self, session: &SessionId) -> Option<BTreeMap<String, Declaration>> {
        let mut withdrawn = None;
        self.runtime
            .send_modify(|runtime| withdrawn = runtime.sessions.remove(session.as_str()));
        withdrawn
    }

    /// End what was registered for `session` alone, with its processes, once
    /// no client is left to answer for it. Configured servers stay.
    pub async fn end_runtime_servers(&self, session: &SessionId) {
        let mut locations = self.entries.lock().await;
        let Some(ended) = self.withdraw(session) else {
            return;
        };
        locations.retain(|key, held| {
            let Some(owner) = SessionKey::parse(key).filter(|key| key.session == session.as_str())
            else {
                return true;
            };
            if owner.folder.is_some() {
                held.release();
                return false;
            }
            for name in ended.keys() {
                held.forget(name);
            }
            true
        });
        self.changed.notify_waiters();
    }

    /// End every connection only the deleted `session` used. Blocking: run it
    /// where the deletion itself runs, off the async workers.
    pub fn end_session(&self, session: &SessionId) {
        let mut locations = self.entries.blocking_lock();
        self.withdraw(session);
        locations.retain(|key, held| {
            let owned = SessionKey::parse(key).is_some_and(|key| key.session == session.as_str());
            if owned {
                held.release();
            }
            !owned
        });
        self.changed.notify_waiters();
    }
}
