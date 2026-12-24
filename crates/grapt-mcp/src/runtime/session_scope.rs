//! Which Sessions a held connection serves.
//!
//! Configured servers belong to a folder and every Session in it shares one
//! connection. A server registered at runtime for one Session speaks with that
//! client's identity, so only that Session may see or call it: while it has
//! one, the Session's connections are held under its own key.
use super::{Declaration, LocationConnections, McpRegistry, RegistryEditError};
use grapt_types::{path::directory_key, SessionId};
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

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
    revision: &'a str,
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
            revision,
            folder: revision.is_empty().then_some(folder),
        })
    }
}

/// The Session whose connections `key` holds, when they are not a folder's.
pub(super) fn owning_session(key: &str) -> Option<SessionId> {
    SessionKey::parse(key).and_then(|key| key.session.parse().ok())
}

/// One request's right to change a Session's runtime servers. It is taken
/// before the request finds the Session, so whatever deletes the Session
/// meanwhile also refuses the change, and the start that follows it: nothing
/// registers or runs for a Session that is gone. Dropping it, or the request,
/// leaves nothing behind.
#[derive(Debug)]
pub struct RuntimeEdit {
    session: SessionId,
    held: Arc<()>,
}

/// What became of a [`RuntimeEdit`]'s Session while its request ran.
#[derive(Debug)]
struct LiveEdit {
    session: SessionId,
    held: Weak<()>,
    ended: bool,
    /// The configuration revision the Session was bound to meanwhile.
    moved_to: Option<String>,
}

/// What a request changes about the runtime servers of one key.
#[derive(Debug)]
pub enum RuntimeChange {
    /// Add one server, or replace the one of that name.
    Add(String, Declaration),
    /// Make these exactly the servers there; the rest are withdrawn.
    Replace(BTreeMap<String, Declaration>),
}

/// A turn's claim on its connections: on the location it began at and, since
/// its Session may gain or lose servers of its own meanwhile, on every other
/// location of that Session.
#[derive(Debug)]
pub struct TurnHold {
    _location: Arc<()>,
    _session: Arc<()>,
}

/// Declarations admitted at runtime, by who they were added for, and what is
/// under way for each Session. Kept apart from the evictable connections, so
/// releasing an idle location cannot erase a registration its client still
/// counts on.
#[derive(Debug, Default)]
pub(super) struct RuntimeServers {
    folders: BTreeMap<String, BTreeMap<String, Declaration>>,
    sessions: BTreeMap<String, BTreeMap<String, Declaration>>,
    turns: BTreeMap<String, Weak<()>>,
    edits: Vec<LiveEdit>,
}

impl RuntimeServers {
    /// Whether a turn of the Session `key` belongs to is still running.
    pub(super) fn in_turn(&self, key: &str) -> bool {
        SessionKey::parse(key)
            .and_then(|key| self.turns.get(key.session))
            .is_some_and(|turn| turn.strong_count() != 0)
    }

    fn hold_turn(&mut self, session: &SessionId) -> Arc<()> {
        self.turns.retain(|_, turn| turn.strong_count() != 0);
        let held = self.turns.get(session.as_str()).and_then(Weak::upgrade);
        let turn = held.unwrap_or_default();
        self.turns
            .insert(session.to_string(), Arc::downgrade(&turn));
        turn
    }

    fn begin_edit(&mut self, edit: &RuntimeEdit) {
        self.edits.retain(|edit| edit.held.strong_count() != 0);
        self.edits.push(LiveEdit {
            session: edit.session.clone(),
            held: Arc::downgrade(&edit.held),
            ended: false,
            moved_to: None,
        });
    }

    /// `edit`, while its Session has not ended.
    fn current(&self, edit: &RuntimeEdit) -> Option<&LiveEdit> {
        let mut edits = self.edits.iter();
        edits.find(|live| live.held.as_ptr() == Arc::as_ptr(&edit.held) && !live.ended)
    }

    /// Whether what `edit` registered may still start at `key`. A Session that
    /// ended, lost its last client or was bound to other configuration need
    /// never look there again, so nothing would end a connection started now.
    pub(super) fn may_start(&self, edit: &RuntimeEdit, key: &str) -> bool {
        let (Some(live), Some(key)) = (self.current(edit), SessionKey::parse(key)) else {
            return false;
        };
        let moved = live.moved_to.as_ref().is_some_and(|to| to != key.revision);
        !moved && self.sessions.contains_key(key.session)
    }

    /// Forget a deleted Session, and refuse what is still about to change it.
    fn end(&mut self, session: &SessionId) {
        self.sessions.remove(session.as_str());
        self.edits_of(session).for_each(|edit| edit.ended = true);
    }

    fn edits_of<'a>(
        &'a mut self,
        session: &'a SessionId,
    ) -> impl Iterator<Item = &'a mut LiveEdit> {
        let edits = self.edits.iter_mut();
        edits.filter(move |edit| edit.session == *session)
    }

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

    /// Apply `change` at `key`, and name what it added, replaced or removed.
    fn change(
        &mut self,
        key: &str,
        change: RuntimeChange,
    ) -> Result<Vec<String>, RegistryEditError> {
        let owners = self.folders.values().chain(self.sessions.values());
        let total = owners.map(BTreeMap::len).sum::<usize>();
        let (owners, owner) = match SessionKey::parse(key) {
            Some(key) => (&mut self.sessions, key.session),
            None => (&mut self.folders, key),
        };
        let mut current = owners.get(owner).cloned().unwrap_or_default();
        let others = total.saturating_sub(current.len());
        let previous = current.clone();
        match change {
            RuntimeChange::Add(name, declaration) => {
                current.insert(name, declaration);
            }
            RuntimeChange::Replace(servers) => current = servers,
        }
        let grows = current.len() > previous.len();
        if grows && others + current.len() > super::MAX_RUNTIME_SERVERS {
            return Err(RegistryEditError::RuntimeCapacity);
        }
        let named = previous.keys().chain(current.keys());
        let changed = named
            .filter(|name| previous.get(*name) != current.get(*name))
            .cloned()
            .collect();
        if current.is_empty() {
            owners.remove(owner);
        } else {
            owners.insert(owner.to_owned(), current);
        }
        Ok(changed)
    }

    /// Retire the connections a change to `names` at `key` made stale. Only
    /// those: every unchanged server keeps running.
    fn retire(
        &self,
        locations: &mut BTreeMap<String, LocationConnections>,
        key: &str,
        names: &[String],
    ) {
        let Some(changed) = SessionKey::parse(key) else {
            // A Session with servers of its own runs its own copy of the
            // folder's, except where it overrides one.
            for (held_at, held) in locations.iter_mut() {
                let owner = SessionKey::parse(held_at);
                let folder = owner.as_ref().map_or(Some(&**held_at), |own| own.folder);
                let own = owner.and_then(|own| self.sessions.get(own.session));
                let overridden = |name: &String| own.is_some_and(|own| own.contains_key(name));
                if folder == Some(key) {
                    let stale = names.iter().filter(|name| !overridden(name));
                    stale.for_each(|name| held.forget(name));
                }
            }
            return;
        };
        let none_left = !self.sessions.contains_key(changed.session);
        locations.retain(|held_at, held| {
            let Some(own) = SessionKey::parse(held_at).filter(|own| own.session == changed.session)
            else {
                return true;
            };
            // With none of its own left it uses the folder's connections.
            if none_left && own.folder.is_some() {
                held.release();
                return false;
            }
            names.iter().for_each(|name| held.forget(name));
            true
        });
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

    /// Begin changing `session`'s runtime servers. Take this before finding
    /// out whether the Session still exists.
    pub fn begin_edit(&self, session: &SessionId) -> RuntimeEdit {
        let edit = RuntimeEdit {
            session: session.clone(),
            held: Arc::default(),
        };
        self.runtime
            .send_modify(|runtime| runtime.begin_edit(&edit));
        edit
    }

    /// Change the runtime servers of whoever `location` keys: one Session
    /// ([`session_key`]), which needs its `edit`, or a folder
    /// ([`folder_key`]). All of the change happens or none of it. Connecting
    /// remains in `with_status`, so runtime and configured servers share one
    /// admission, replacement, and connection-count path.
    pub async fn change_runtime(
        &self,
        location: &str,
        edit: Option<&RuntimeEdit>,
        change: RuntimeChange,
    ) -> Result<(), RegistryEditError> {
        let mut locations = self.entries.lock().await;
        let mut outcome = Ok(());
        self.runtime.send_modify(|runtime| {
            let owned = edit.is_none_or(|edit| {
                runtime.current(edit).is_some()
                    && SessionKey::parse(location)
                        .is_some_and(|key| key.session == edit.session.as_str())
            });
            if !owned {
                outcome = Err(RegistryEditError::SessionEnded);
                return;
            }
            outcome = runtime
                .change(location, change)
                .map(|names| runtime.retire(&mut locations, location, &names));
        });
        self.changed.notify_waiters();
        outcome
    }

    /// End what was registered for `session` alone, with its processes, once
    /// no client is left to answer for it. Configured servers stay.
    /// `unwatched` is asked while no other change can happen, so a client that
    /// returned and registered again keeps its servers.
    pub async fn end_runtime_servers(&self, session: &SessionId, unwatched: impl FnOnce() -> bool) {
        let mut locations = self.entries.lock().await;
        if !unwatched() {
            return;
        }
        // Which revision this names does not matter: all of them are ended.
        let key = session_key(session, None, "");
        self.runtime.send_modify(|runtime| {
            let ended = runtime.change(&key, RuntimeChange::Replace(BTreeMap::new()));
            if let Ok(names) = ended {
                runtime.retire(&mut locations, &key, &names);
            }
        });
        self.changed.notify_waiters();
    }

    /// End every connection only the deleted `session` used. Blocking: run it
    /// where the deletion itself runs, off the async workers.
    pub fn end_session(&self, session: &SessionId) {
        let mut locations = self.entries.blocking_lock();
        self.runtime.send_modify(|runtime| runtime.end(session));
        release_sessions(&mut locations, session, |_| false);
        self.changed.notify_waiters();
    }

    /// End the connections `session` started under any configuration bound to
    /// it before `revision`. Blocking, as [`Self::end_session`] is.
    pub fn retire_revisions(&self, session: &SessionId, revision: Option<u64>) {
        let current = revision.map_or_else(String::new, |revision| revision.to_string());
        let mut locations = self.entries.blocking_lock();
        self.runtime.send_modify(|runtime| {
            let edits = runtime.edits_of(session);
            edits.for_each(|edit| edit.moved_to = Some(current.clone()));
        });
        release_sessions(&mut locations, session, |key| key.revision == current);
        self.changed.notify_waiters();
    }

    /// Release one location a request started from configuration that changed
    /// while it did; nothing will read it again.
    pub async fn release_location(&self, location: &str) {
        if let Some(held) = self.entries.lock().await.remove(location) {
            held.release();
        }
        self.changed.notify_waiters();
    }

    /// A turn owns its connections through provider work and local tools.
    /// Weak retention needs no async cleanup and cannot outlive the turn drain.
    pub async fn hold_location(&self, location: &str, session: &SessionId) -> Option<TurnHold> {
        let mut locations = self.entries.lock().await;
        if !self.make_room(&mut locations, location) {
            return None;
        }
        let held = locations.entry(location.to_owned()).or_default();
        held.last_read = super::next_read_ordinal();
        held.last_read_ms = self.clock.now().as_millis();
        let token = held.active.upgrade().unwrap_or_default();
        held.active = Arc::downgrade(&token);
        let mut turn = Arc::default();
        self.runtime
            .send_modify(|runtime| turn = runtime.hold_turn(session));
        Some(TurnHold {
            _location: token,
            _session: turn,
        })
    }
}

/// Release `session`'s locations, except those `keep` admits.
fn release_sessions(
    locations: &mut BTreeMap<String, LocationConnections>,
    session: &SessionId,
    keep: impl Fn(&SessionKey<'_>) -> bool,
) {
    locations.retain(|key, held| {
        let own = SessionKey::parse(key).filter(|key| key.session == session.as_str());
        let kept = own.is_none_or(|own| keep(&own));
        if !kept {
            held.release();
        }
        kept
    });
}
