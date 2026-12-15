use super::*;
use crate::transport::{FramePoll, Transport, WireResponse};

#[derive(Debug)]
struct LostRewind {
    inner: ContractDouble,
    lose: usize,
    commits: Vec<Vec<u8>>,
    refuse_history: bool,
    corrupt_history: bool,
}
impl Transport for LostRewind {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        if matches!(
            request.operation(),
            Operation::Session(SessionOperation::MessageList)
                | Operation::Session(SessionOperation::Snapshot)
        ) {
            if self.refuse_history {
                return Err(TransportError::Unavailable {
                    reason: "service reconnecting".into(),
                });
            }
            if self.corrupt_history {
                return Ok(WireResponse {
                    status: 200,
                    body: b"not JSON".to_vec(),
                });
            }
        }
        let response = self.inner.call(request)?;
        if request.operation() == Operation::Session(SessionOperation::Rewind) {
            self.commits
                .push(request.body().unwrap_or_default().to_vec());
            if self.lose > 0 {
                self.lose -= 1;
                return Err(TransportError::AfterSend {
                    reason: "injected lost rewind response".into(),
                });
            }
        }
        Ok(response)
    }
}
impl Connection for LostRewind {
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

fn fixture(lose: usize) -> Client<LostRewind> {
    fixture_reopening(lose, "reopen this")
}

/// As `fixture`, with `latest` as the prompt a rewind of one reopens.
fn fixture_reopening(lose: usize, latest: &str) -> Client<LostRewind> {
    let mut client = Client::new(
        LostRewind {
            inner: ContractDouble::new(),
            lose,
            commits: Vec::new(),
            refuse_history: false,
            corrupt_history: false,
        },
        Bounds::PRODUCTION,
    );
    client
        .select_first_offer()
        .unwrap_or_else(|error| panic!("select: {error}"));
    client
        .create_session()
        .unwrap_or_else(|error| panic!("create: {error}"));
    client
        .submit_prompt("keep this")
        .unwrap_or_else(|error| panic!("first prompt: {error}"));
    client
        .pump()
        .unwrap_or_else(|error| panic!("first response: {error}"));
    client
        .submit_prompt(latest)
        .unwrap_or_else(|error| panic!("second prompt: {error}"));
    client
        .pump()
        .unwrap_or_else(|error| panic!("second response: {error}"));
    client
}

/// Rewind the latest prompt as the command lane would; the reopened prompt.
fn rewind(client: &mut Client<LostRewind>) -> Result<String, ClientError> {
    let first = client.prepare_rewind(1, None);
    match run_steps(client, first)? {
        Done::Rewound(prompt) => Ok(prompt),
        _ => Err(ClientError::InvalidInput(
            "rewind settled without its prompt",
        )),
    }
}

#[test]
fn rw_lost_reply_retries_the_same_cut_once_and_rebuilds_history() {
    let mut client = fixture(1);
    let prompt = rewind(&mut client).unwrap_or_else(|error| panic!("rewind: {error}"));
    assert_eq!(prompt, "reopen this");
    client
        .pump()
        .unwrap_or_else(|error| panic!("history reload: {error}"));
    assert_rewound_transcript(&client);
    assert_eq!(client.connection.commits.len(), 2);
    assert_eq!(client.connection.commits[0], client.connection.commits[1]);
    let session = client
        .selected()
        .cloned()
        .unwrap_or_else(|| panic!("missing session"));
    assert_eq!(client.connection.inner.user_inputs(&session).len(), 1);
}

#[test]
fn rw_unknown_outcome_requires_reload_before_more_edits_or_prompts() {
    let mut client = fixture(2);
    assert!(matches!(
        rewind(&mut client),
        Err(ClientError::RewindUnconfirmed)
    ));
    assert!(matches!(
        rewind(&mut client),
        Err(ClientError::RewindUnconfirmed)
    ));
    assert_eq!(
        client.submit_prompt("new draft"),
        Err(ClientError::RewindUnconfirmed)
    );
    assert_eq!(client.connection.commits.len(), 2);
    let session = client
        .selected()
        .cloned()
        .unwrap_or_else(|| panic!("missing session"));
    client
        .select(&session)
        .unwrap_or_else(|error| panic!("reload: {error}"));
    assert_eq!(client.connection.inner.user_inputs(&session).len(), 1);
    client
        .submit_prompt("new draft")
        .unwrap_or_else(|error| panic!("new prompt: {error}"));
    assert_eq!(client.connection.inner.user_inputs(&session).len(), 2);
}

#[test]
fn rw_reconnecting_history_reloads_without_another_cut() {
    let mut client = fixture(0);
    browse_before_rewind(&mut client);
    let revision = client.history_revision();
    let session = client
        .selected()
        .cloned()
        .unwrap_or_else(|| panic!("session"));
    let retained = client
        .connection
        .inner
        .user_inputs(&session)
        .first()
        .cloned()
        .unwrap_or_else(|| panic!("retained input identity"));
    client.connection.refuse_history = true;
    let prompt = rewind(&mut client).unwrap_or_else(|e| panic!("rewind: {e}"));
    assert_eq!(prompt, "reopen this");
    assert!(client.recovery.history.is_some(), "the reload is queued");
    // A refused read leaves the reload due again, never dropped.
    client
        .pump()
        .unwrap_or_else(|e| panic!("refused history read: {e}"));
    assert!(!client.browsing_history());
    assert!(client.history_revision() > revision);
    assert_eq!(client.history_edges(), (false, false));
    assert!(
        client.display_view().is_none(),
        "the stale reading page must be gone"
    );
    let wait = client
        .recovery_wait()
        .unwrap_or_else(|| panic!("the reload is retried"));
    assert!(
        client.view().is_none(),
        "old conversation must not survive the cut"
    );
    client.connection.refuse_history = false;
    let due = client.recovery.started.elapsed() + wait;
    client
        .pump_at(due)
        .unwrap_or_else(|e| panic!("history recovery: {e}"));
    assert_rewound_transcript(&client);
    assert!(client.recovery.history.is_none());
    assert_eq!(
        client.recovery_wait(),
        None,
        "a healthy client has no recovery timer"
    );
    assert_eq!(client.connection.commits.len(), 1);
    let session = client
        .selected()
        .cloned()
        .unwrap_or_else(|| panic!("session"));
    assert_eq!(
        client.connection.inner.user_inputs(&session),
        vec![retained]
    );
}

#[test]
fn rw_malformed_history_reports_failure_and_preserves_the_reopened_prompt() {
    let mut client = fixture(0);
    client.connection.corrupt_history = true;
    let prompt = rewind(&mut client).unwrap_or_else(|e| panic!("rewind: {e}"));
    assert_eq!(prompt, "reopen this");
    assert!(client.pump().is_err(), "a malformed history is reported");
    assert!(client.recovery.history.is_none());
    assert_eq!(client.connection.commits.len(), 1);
}

fn browse_before_rewind(client: &mut Client<LostRewind>) {
    client.enable_paged_history();
    assert!(client
        .browse_history(crate::client::HistoryMove::Beginning)
        .unwrap_or_else(|e| panic!("browse: {e}")));
    assert!(client.browsing_history());
    let view = client
        .display_view()
        .unwrap_or_else(|| panic!("reading page"));
    assert!(view
        .slices
        .iter()
        .any(|slice| slice.text.contains("reopen this")));
}

fn assert_rewound_transcript(client: &Client<LostRewind>) {
    assert!(!client.browsing_history());
    let view = client
        .display_view()
        .unwrap_or_else(|| panic!("reloaded transcript"));
    assert!(view
        .slices
        .iter()
        .any(|slice| slice.text.contains("keep this")));
    assert!(!view
        .slices
        .iter()
        .any(|slice| slice.text.contains("reopen this")));
}

#[test]
fn rw_immediate_history_refresh_replaces_the_browsed_page_at_the_confirmed_cut() {
    let mut client = fixture(0);
    browse_before_rewind(&mut client);
    let revision = client.history_revision();
    let prompt = rewind(&mut client).unwrap_or_else(|e| panic!("rewind: {e}"));
    assert_eq!(prompt, "reopen this");
    client
        .pump()
        .unwrap_or_else(|e| panic!("history reload: {e}"));
    assert!(client.history_revision() > revision);
    assert_rewound_transcript(&client);
    assert_eq!(client.connection.commits.len(), 1);
}

#[test]
fn rw_a_preview_answered_after_the_session_moved_cuts_nothing() {
    let mut client = fixture(0);
    let preview = client
        .prepare_rewind(1, None)
        .unwrap_or_else(|e| panic!("prepare: {e}"));
    let response = client.connection.call(&preview.request);
    let other = client
        .create_session()
        .unwrap_or_else(|e| panic!("other session: {e}"));
    assert!(client.accept(preview, response).is_err());
    assert_eq!(client.selected(), Some(&other));
    assert!(client.connection.commits.is_empty(), "no cut was sent");
    assert!(client.submissions.rewind_uncertain.is_none());
}

/// The cut and the Session it was run for, after its preview was answered.
fn cut_for(client: &mut Client<LostRewind>) -> (PreparedCall, SessionWireId) {
    let session = client
        .selected()
        .cloned()
        .unwrap_or_else(|| panic!("session"));
    let preview = client
        .prepare_rewind(1, None)
        .unwrap_or_else(|e| panic!("prepare: {e}"));
    let answer = client.connection.call(&preview.request);
    let Ok(Accepted::Next(cut)) = client.accept(preview, answer) else {
        panic!("the preview leads to the cut");
    };
    (cut, session)
}

#[test]
fn rw_no_retry_is_sent_once_the_selection_moved() {
    let mut client = fixture(1);
    let (cut, session) = cut_for(&mut client);
    let lost = client.connection.call(&cut.request);
    client
        .create_session()
        .unwrap_or_else(|e| panic!("other session: {e}"));
    assert!(matches!(
        client.accept(cut, lost),
        Err(ClientError::RewindUnconfirmed)
    ));
    assert_eq!(client.connection.commits.len(), 1, "no retry was sent");
    assert_eq!(client.submissions.rewind_uncertain, Some(session));
}

#[test]
fn rw_a_cut_landing_after_the_selection_moved_keeps_its_prompt() {
    let mut client = fixture(0);
    let (cut, _) = cut_for(&mut client);
    let answer = client.connection.call(&cut.request);
    let other = client
        .create_session()
        .unwrap_or_else(|e| panic!("other session: {e}"));
    let done = client.accept(cut, answer);
    assert!(
        matches!(&done, Ok(Accepted::Done(Done::Rewound(prompt))) if prompt == "reopen this"),
        "{done:?}"
    );
    assert_eq!(client.selected(), Some(&other));
}

/// A preview read before leaving the Session and coming back authorizes no
/// cut: the stamp is taken before the preview is sent.
#[test]
fn rw_a_preview_answered_after_a_round_trip_cuts_nothing() {
    let mut client = fixture(0);
    let session = client
        .selected()
        .cloned()
        .unwrap_or_else(|| panic!("session"));
    let preview = client
        .prepare_rewind(1, None)
        .unwrap_or_else(|e| panic!("prepare: {e}"));
    let answer = client.connection.call(&preview.request);
    client
        .create_session()
        .unwrap_or_else(|e| panic!("away: {e}"));
    client
        .select(&session)
        .unwrap_or_else(|e| panic!("back: {e}"));
    assert!(client.accept(preview, answer).is_err());
    assert!(client.connection.commits.is_empty(), "no cut was sent");
    assert_eq!(client.selected(), Some(&session));
}

/// A chooser's rewind cuts only the prompt it showed for that position;
/// a different selection is refused before anything is cut.
#[test]
fn a_shown_prompt_rewind_cuts_only_the_prompt_it_showed() {
    let mut client = fixture(0);
    let shown = |text: &str, whole| ShownPrompt {
        text: text.into(),
        whole,
    };
    for wrong in [
        shown("keep this", true),
        shown("reopen", true),
        shown("keep", false),
    ] {
        let first = client.prepare_rewind(1, Some(wrong.clone()));
        let refused = run_steps(&mut client, first);
        assert!(
            matches!(&refused, Err(ClientError::Body { reason, .. }) if reason.contains("nothing was cut")),
            "{wrong:?}: {refused:?}"
        );
    }
    assert!(client.connection.commits.is_empty());
    let first = client.prepare_rewind(1, Some(shown("reopen", false)));
    assert!(matches!(
        run_steps(&mut client, first),
        Ok(Done::Rewound(prompt)) if prompt == "reopen this"
    ));
    assert_eq!(client.connection.commits.len(), 1);
}

/// The shown prompt is compared as raw UTF-8: tabs, escapes and control
/// characters that a row displays differently still match their prompt.
#[test]
fn a_shown_prompt_with_control_characters_still_matches_its_prompt() {
    let raw = "tab\there \u{1b}[31mred\u{7}";
    for (text, whole) in [(raw, true), ("tab\the", false)] {
        let mut client = fixture_reopening(0, raw);
        let shown = ShownPrompt {
            text: text.into(),
            whole,
        };
        let first = client.prepare_rewind(1, Some(shown));
        assert!(
            matches!(run_steps(&mut client, first), Ok(Done::Rewound(prompt)) if prompt == raw),
            "{text:?} was refused"
        );
        assert_eq!(client.connection.commits.len(), 1);
    }
}
