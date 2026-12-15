use super::*;
use crate::transport::{FramePoll, Transport, WireResponse};

#[derive(Debug, Default)]
enum Fault {
    #[default]
    None,
    Refuse,
    MalformedAck,
    LookupUnavailable,
    LostReply,
    /// Every list page comes back with no rows and a cursor, as when the
    /// server stopped among rows it could not read before listing any.
    SkippedPage,
    /// The list answers 503, as when every row to its end was unreadable.
    ListUnavailable,
    /// The optional subagent-model answer is lost.
    SubagentsLost,
    /// The next Session read answers 404.
    LookupMissing,
}
#[derive(Debug)]
struct Peer {
    inner: ContractDouble,
    fault: Fault,
    search: Option<Vec<(String, String)>>,
}
impl Transport for Peer {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        if request.operation() == Operation::Session(SessionOperation::Get)
            && matches!(self.fault, Fault::LookupUnavailable)
        {
            self.fault = Fault::None;
            return Ok(WireResponse {
                status: 503,
                body: Vec::new(),
            });
        }
        if request.operation() == Operation::Session(SessionOperation::Delete) {
            if matches!(self.fault, Fault::Refuse) {
                self.fault = Fault::None;
                return Ok(WireResponse {
                    status: 403,
                    body: Vec::new(),
                });
            }
            if matches!(self.fault, Fault::MalformedAck) {
                self.fault = Fault::None;
                return Ok(WireResponse {
                    status: 200,
                    body: b"not an acknowledgement".to_vec(),
                });
            }
            let response = self.inner.call(request)?;
            if matches!(self.fault, Fault::LostReply) {
                self.fault = Fault::None;
                return Err(TransportError::AfterSend {
                    reason: "Deletion committed; reply lost".into(),
                });
            }
            return Ok(response);
        }
        let query = |key: &str| {
            request
                .query()
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        if let Some(answer) = self.session_read_fault(request) {
            return answer;
        }
        if request.operation() == Operation::Session(SessionOperation::List)
            && matches!(self.fault, Fault::ListUnavailable)
        {
            return Ok(WireResponse {
                status: 503,
                body: Vec::new(),
            });
        }
        if request.operation() == Operation::Session(SessionOperation::List)
            && matches!(self.fault, Fault::SkippedPage)
        {
            let mut empty: serde_json::Value =
                serde_json::from_slice(&crate::wire::encode_sessions(Vec::new()).map_err(|e| {
                    TransportError::Unavailable {
                        reason: e.to_string(),
                    }
                })?)
                .map_err(|e| TransportError::Unavailable {
                    reason: e.to_string(),
                })?;
            empty["cursor"]["next"] = serde_json::Value::String("past-skipped".into());
            return Ok(WireResponse {
                status: 200,
                body: empty.to_string().into_bytes(),
            });
        }
        let mut response = self.inner.call(request)?;
        if request.operation() == Operation::Session(SessionOperation::List) {
            if let Some(search) = query("search") {
                self.search = Some(request.query().to_vec());
                let mut value: serde_json::Value =
                    serde_json::from_slice(&response.body).map_err(|e| {
                        TransportError::Unavailable {
                            reason: e.to_string(),
                        }
                    })?;
                if let Some(rows) = value
                    .get_mut("data")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    rows.retain(|row| {
                        row["title"].as_str().is_some_and(|title| {
                            title.to_lowercase().contains(&search.to_lowercase())
                        })
                    });
                }
                response.body =
                    serde_json::to_vec(&value).map_err(|e| TransportError::Unavailable {
                        reason: e.to_string(),
                    })?;
            }
        }
        Ok(response)
    }
}
impl Peer {
    /// An injected answer for a Session open's reads, if one is due.
    fn session_read_fault(
        &mut self,
        request: &WireRequest,
    ) -> Option<Result<WireResponse, TransportError>> {
        match (request.operation(), &self.fault) {
            (Operation::Session(SessionOperation::Get), Fault::LookupMissing) => {
                self.fault = Fault::None;
                Some(Ok(WireResponse {
                    status: 404,
                    body: Vec::new(),
                }))
            }
            (Operation::Session(SessionOperation::SubagentModelGet), Fault::SubagentsLost) => {
                Some(Err(TransportError::AfterSend {
                    reason: "subagent model answer lost".into(),
                }))
            }
            _ => None,
        }
    }
}
impl Connection for Peer {
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        self.inner.poll_frame()
    }
    fn resubscribe(&mut self) {
        self.inner.resubscribe();
    }
    fn subscribed(&self) -> bool {
        self.inner.subscribed()
    }
}

#[test]
fn kss_session_management_targets_rows_and_preserves_state_until_deletion_is_acknowledged(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut client = Client::new(
        Peer {
            inner: ContractDouble::new(),
            fault: Fault::None,
            search: None,
        },
        Bounds::PRODUCTION,
    );
    client.select_first_offer()?;
    let first = client.create_session()?;
    let second = client.create_session()?;
    prove(&mut client);
    client.submit_prompt("already queued before deletion")?;
    let third = client.create_session()?;
    client.select(&first)?;
    client.rename_session(&second, " Find me ")?;
    assert_eq!(client.selected(), Some(&first));
    let catalog = client.sessions().to_vec();
    let found = client.search_sessions("find")?.rows;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, second);
    assert_eq!(found[0].detail.directory.as_deref(), Some("/work"));
    assert!(found[0].detail.updated_ms.is_some());
    assert_eq!(client.sessions(), catalog);
    let query = client
        .peer_mut()
        .search
        .as_ref()
        .ok_or("search was not sent")?;
    assert!(query
        .iter()
        .any(|row| row == &("search".into(), "find".into())));
    assert!(query
        .iter()
        .any(|row| row == &("limit".into(), "128".into())));
    assert_confirmed_deletion(&mut client, &first, &second)?;
    assert_uncertain_deletion_keeps_view(&mut client, &first)?;
    client.peer_mut().inner.restart();
    let mut reopened = Client::new(client.connection, Bounds::PRODUCTION);
    reopened.select_first_offer()?;
    reopened.refresh_sessions()?;
    assert!(reopened
        .sessions()
        .iter()
        .all(|row| row.id != first && row.id != second));
    assert!(
        reopened.resume_session(&first).is_err(),
        "durable deletion must survive reconnect"
    );
    assert!(reopened.selected().is_none() && reopened.view_of(&first).is_none());
    reopened.select(&third)?;
    reopened.delete_session(&third)?;
    assert!(reopened.selected().is_none() && reopened.view_of(&third).is_none());
    assert_bounded_catalog_keeps_selected_search_result()?;

    Ok(())
}

fn assert_confirmed_deletion(
    client: &mut Client<Peer>,
    first: &SessionWireId,
    second: &SessionWireId,
) -> Result<(), Box<dyn std::error::Error>> {
    client.peer_mut().fault = Fault::Refuse;
    assert!(client.delete_session(second).is_err());
    assert!(client.sessions().iter().any(|row| &row.id == second));
    assert!(client.view_of(second).is_some());
    assert_eq!(client.selected(), Some(first));
    client.peer_mut().fault = Fault::MalformedAck;
    assert!(
        client.delete_session(second).is_err(),
        "malformed success cannot confirm deletion"
    );
    assert!(client.sessions().iter().any(|row| &row.id == second));
    client.delete_session(second)?;
    client.pump()?;
    assert!(client.sessions().iter().all(|row| &row.id != second));
    assert!(
        client.view_of(second).is_none(),
        "confirmed deletion must evict cached history"
    );
    assert_eq!(
        client.selected(),
        Some(first),
        "deleting another row must retain attachment"
    );
    client.peer_mut().inner.restart();
    client.refresh_sessions()?;
    assert!(client.sessions().iter().all(|row| &row.id != second));
    Ok(())
}

fn assert_uncertain_deletion_keeps_view(
    client: &mut Client<Peer>,
    first: &SessionWireId,
) -> Result<(), Box<dyn std::error::Error>> {
    client.peer_mut().fault = Fault::LostReply;
    assert!(client.delete_session(first).is_err());
    assert_eq!(
        client.selected(),
        Some(first),
        "an unconfirmed result cannot detach the view"
    );
    assert!(client.view_of(first).is_some());
    client.peer_mut().fault = Fault::LookupUnavailable;
    assert!(client.resume_session(first).is_err());
    assert_eq!(
        client.selected(),
        Some(first),
        "an unreadable lookup cannot retire a session"
    );
    assert!(client.view_of(first).is_some());
    assert!(client.resume_session(first).is_err());
    assert!(
        client.selected().is_none() && client.view_of(first).is_none(),
        "explicit not-found retires the stale view"
    );
    Ok(())
}

fn assert_bounded_catalog_keeps_selected_search_result() -> Result<(), Box<dyn std::error::Error>> {
    let mut bounded = Client::new(
        ContractDouble::new(),
        Bounds {
            max_retained_sessions: 1,
            ..Bounds::PRODUCTION
        },
    );
    bounded.select_first_offer()?;
    bounded.create_session()?;
    let outside_page = bounded.create_session()?;
    bounded.resume_session(&outside_page)?;
    bounded.refresh_sessions()?;
    assert_eq!(bounded.sessions().len(), 1);
    assert_eq!(
        bounded.sessions()[0].id,
        outside_page,
        "a selected search result must survive a bounded catalog refresh"
    );
    Ok(())
}

#[test]
fn a_list_stalled_by_skipped_rows_keeps_the_catalog_and_says_so(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut client = Client::new(
        Peer {
            inner: ContractDouble::new(),
            fault: Fault::None,
            search: None,
        },
        Bounds::PRODUCTION,
    );
    client.select_first_offer()?;
    let session = client.create_session()?;
    client.rename_session(&session, "Find me")?;
    client.refresh_sessions()?;
    let catalog = client.sessions().to_vec();
    assert!(catalog.iter().any(|row| row.id == session));
    client.peer_mut().fault = Fault::SkippedPage;
    client.refresh_sessions()?;
    assert_eq!(client.catalog_reach(), CatalogReach::Stalled);
    assert_eq!(
        client.sessions(),
        catalog,
        "a stalled read erased the catalog"
    );
    let found = client.search_sessions("find")?;
    assert!(found.rows.is_empty());
    assert_eq!(found.reach, CatalogReach::Stalled);
    client.peer_mut().fault = Fault::ListUnavailable;
    assert!(client.refresh_sessions().is_err());
    assert_eq!(
        client.sessions(),
        catalog,
        "an unavailable list erased the catalog"
    );
    Ok(())
}

/// The list read entering `made`, prepared in the current selection and
/// answered before any later one.
fn entry<C: Connection>(
    client: &mut Client<C>,
    made: &SessionWireId,
) -> (PreparedCall, Result<WireResponse, TransportError>) {
    let stamp = client.selection_stamp();
    let Ok(Accepted::Next(list)) = client.prepare_enter_created(made, stamp) else {
        panic!("the entry starts with the list read");
    };
    let answer = client.connection.call(&list.request);
    (list, answer)
}

/// Whether a step settled `made` as made but not entered.
fn unentered(settled: Result<Accepted, ClientError>, made: &SessionWireId) -> bool {
    matches!(settled, Ok(Accepted::Done(Done::Made(session, _))) if &session == made)
}

/// A fork child or created Session whose entry is still being read is never
/// entered over a Session opened meanwhile, such as a worktree's, and is
/// still named.
#[test]
fn a_made_session_is_never_entered_once_the_selection_moved() {
    let mut client = super::client();
    let made = client
        .create_session()
        .unwrap_or_else(|error| panic!("made: {error}"));
    client
        .create_session()
        .unwrap_or_else(|error| panic!("origin: {error}"));
    // Held at the Session list read.
    let (list, answer) = entry(&mut client, &made);
    let opened = client
        .create_session()
        .unwrap_or_else(|error| panic!("opened: {error}"));
    assert!(unentered(client.accept(list, answer), &made));
    assert_eq!(client.selected(), Some(&opened));
    // Held at the subagent read, after the list was applied.
    let (list, answer) = entry(&mut client, &made);
    let Ok(Accepted::Next(subagents)) = client.accept(list, answer) else {
        panic!("the list read leads to the subagent read");
    };
    let answer = client.connection.call(&subagents.request);
    let moved = client
        .create_session()
        .unwrap_or_else(|error| panic!("moved: {error}"));
    assert!(unentered(client.accept(subagents, answer), &made));
    assert_eq!(client.selected(), Some(&moved));
}

/// Leaving a Session and coming back to it is still a new selection: a made
/// Session read before the round trip is not entered over it.
#[test]
fn a_made_session_is_not_entered_after_a_round_trip_back_to_its_origin() {
    let mut client = super::client();
    let made = client
        .create_session()
        .unwrap_or_else(|error| panic!("made: {error}"));
    let other = client
        .create_session()
        .unwrap_or_else(|error| panic!("other: {error}"));
    let origin = client
        .create_session()
        .unwrap_or_else(|error| panic!("origin: {error}"));
    let (list, answer) = entry(&mut client, &made);
    round_trip(&mut client, &other, &origin);
    assert!(unentered(client.accept(list, answer), &made));
    assert_eq!(client.selected(), Some(&origin));
}

/// A confirmed `/new` whose selection round-tripped settles named.
#[test]
fn a_confirmed_creation_after_a_round_trip_settles_named() {
    let mut client = super::client();
    let other = client
        .create_session()
        .unwrap_or_else(|error| panic!("other: {error}"));
    let origin = client
        .create_session()
        .unwrap_or_else(|error| panic!("origin: {error}"));
    let create = client
        .prepare_create_session()
        .unwrap_or_else(|error| panic!("create: {error}"));
    let answer = client.connection.call(&create.request);
    round_trip(&mut client, &other, &origin);
    let settled = client.accept(create, answer);
    let Ok(Accepted::Done(Done::Made(made, _))) = settled else {
        panic!("a confirmed creation settles named: {settled:?}");
    };
    assert_ne!(made, origin);
    assert_eq!(client.selected(), Some(&origin));
}

/// A refused stale entry leaves the catalog the newer selection read.
#[test]
fn a_refused_made_session_keeps_the_newly_opened_sessions_row() {
    let mut client = super::client();
    let made = client
        .create_session()
        .unwrap_or_else(|error| panic!("made: {error}"));
    // Read before the newer Session exists.
    let (list, answer) = entry(&mut client, &made);
    let newer = client
        .create_session()
        .unwrap_or_else(|error| panic!("newer: {error}"));
    assert!(unentered(client.accept(list, answer), &made));
    assert_eq!(client.selected(), Some(&newer));
    assert!(client.sessions().iter().any(|row| row.id == newer));
}

fn round_trip<C: Connection>(client: &mut Client<C>, away: &SessionWireId, back: &SessionWireId) {
    for session in [away, back] {
        client
            .select(session)
            .unwrap_or_else(|error| panic!("select: {error}"));
    }
}

fn lost_subagents_client() -> (Client<Peer>, SessionWireId) {
    let mut client = Client::new(
        Peer {
            inner: ContractDouble::new(),
            fault: Fault::None,
            search: None,
        },
        Bounds::PRODUCTION,
    );
    client
        .select_first_offer()
        .unwrap_or_else(|error| panic!("offer: {error}"));
    let saved = client
        .create_session()
        .unwrap_or_else(|error| panic!("saved: {error}"));
    client
        .create_session()
        .unwrap_or_else(|error| panic!("current: {error}"));
    client.connection.fault = Fault::SubagentsLost;
    (client, saved)
}

/// The subagent model is optional: losing its answer still opens the saved
/// Session, and says so.
#[test]
fn a_lost_subagent_model_answer_still_opens_the_saved_session() {
    let (mut client, saved) = lost_subagents_client();
    let stamp = client.selection_stamp();
    let first = client.prepare_open(&saved, stamp);
    let opened = super::run_steps(&mut client, first);
    assert!(
        matches!(opened, Ok(Done::OpenedWithoutSubagents(_))),
        "{opened:?}"
    );
    assert_eq!(client.selected(), Some(&saved));
}

/// An open whose optional read was lost after another selection installs
/// nothing over it.
#[test]
fn a_lost_subagent_model_answer_after_a_selection_opens_nothing() {
    let (mut client, saved) = lost_subagents_client();
    let stamp = client.selection_stamp();
    let mut call = client
        .prepare_open(&saved, stamp)
        .unwrap_or_else(|error| panic!("open: {error}"));
    while call.request.operation() != Operation::Session(SessionOperation::SubagentModelGet) {
        let answer = client.connection.call(&call.request);
        let Ok(Accepted::Next(next)) = client.accept(call, answer) else {
            panic!("the open reaches its subagent read");
        };
        call = next;
    }
    let lost = client.connection.call(&call.request);
    client.connection.fault = Fault::None;
    let moved = client
        .create_session()
        .unwrap_or_else(|error| panic!("moved: {error}"));
    assert!(client.accept(call, lost).is_err());
    assert_eq!(client.selected(), Some(&moved));
}

/// A stale 404 for an open overtaken by a fresh selection of the same
/// Session forgets nothing: the Session stays selected and listed.
#[test]
fn a_stale_missing_answer_after_a_fresh_selection_forgets_nothing() {
    let (mut client, saved) = lost_subagents_client();
    client.connection.fault = Fault::LookupMissing;
    let stamp = client.selection_stamp();
    let open = client
        .prepare_open(&saved, stamp)
        .unwrap_or_else(|error| panic!("open: {error}"));
    let stale = client.connection.call(&open.request);
    client
        .select(&saved)
        .unwrap_or_else(|error| panic!("fresh selection: {error}"));
    assert!(client.accept(open, stale).is_err());
    assert_eq!(client.selected(), Some(&saved));
    assert!(client.sessions().iter().any(|row| row.id == saved));
}

#[test]
fn a_long_run_keeps_few_views_and_a_forgotten_session_refuses_nothing_else(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut client = client();
    let mut made = Vec::new();
    for index in 0..=crate::client::session_store::RETAINED_VIEWS {
        made.push(client.create_session()?);
        prove(&mut client);
        client.pump()?;
        // An unconfirmed prompt keeps its custody, not its whole view.
        if index + 1 < crate::client::session_store::RETAINED_VIEWS {
            client
                .connection
                .set_fault(crate::double::Fault::PromptReplyLostUnconfirmed);
            assert_eq!(client.submit_prompt("held"), Err(ClientError::Unconfirmed));
        }
    }
    assert_eq!(
        client.store.views.len(),
        crate::client::session_store::RETAINED_VIEWS
    );
    assert!(
        !client.store.views.contains_key(&made[0]),
        "the least recent view went"
    );
    assert!(
        client.holds_unconfirmed(&made[0]),
        "its prompt custody stayed"
    );
    assert_eq!(
        client.stream.cursor.watermark(&made[0]),
        None,
        "with its watermark"
    );
    let (left, current) = (&made[made.len() - 2], &made[made.len() - 1]);
    client.submissions.undo.uncertain = Some(left.clone());
    client.submissions.rewind_uncertain = Some(left.clone());
    client.delete_session(left)?;
    assert_eq!(client.selected(), Some(current));
    assert!(
        client.submissions.undo.uncertain.is_none()
            && client.submissions.rewind_uncertain.is_none()
    );
    assert!(
        client.prepare_file_undo().is_ok(),
        "the other Session can undo"
    );
    Ok(())
}
