use super::*;
use crate::auth::{AuthenticationPolicyVersion, SeatTrustBoundary, SubjectId};
use crate::directory::{MaxPrincipalMappings, SeatDirectoryEntry, SeatPrincipalDirectory};
use crate::test_clock::FixedClock;
use grapt_types::{DeterministicAuthorities, IdAuthority, IdToken, SeatRecipientId};

type TestResult = Result<(), Box<dyn std::error::Error>>;
#[derive(Debug)]
struct Ids(&'static str);
impl IdAuthority for Ids {
    fn mint(&self) -> IdToken {
        IdToken::new(self.0).unwrap_or_else(|| panic!("fixture client"))
    }
}

fn principal(
    subject: &str,
    client: &'static str,
) -> Result<SealedPrincipal, Box<dyn std::error::Error>> {
    let id = SubjectId::try_new(subject)?;
    let directory = SeatPrincipalDirectory::configure(
        vec![SeatDirectoryEntry::new(
            id.clone(),
            SeatRecipientId::try_new("seat-approval")?,
        )],
        MaxPrincipalMappings::try_new(1)?,
        &DeterministicAuthorities::new(&FixedClock(1), &Ids(client)),
    )?;
    let boundary = SeatTrustBoundary::new(
        AuthenticationPolicyVersion::try_new("approval-policy")?,
        directory,
    );
    Ok(SealedPrincipal::seal(boundary.authenticate_fixture(id)?))
}

fn hub(
    pending: usize,
    subscribers: usize,
) -> Result<Arc<DogfoodEventHub>, Box<dyn std::error::Error>> {
    Ok(Arc::new(DogfoodEventHub::try_new(
        SseLimits::try_new(SseLimitValues {
            subscribers,
            pending_events: pending,
            event_bytes: MAX_SSE_EVENT_BYTES,
            frame_bytes: MAX_SSE_FRAME_BYTES,
        })?,
        ServerConnectedEvent::new(
            super::super::super::WireId::parse("evt_approval_connected".into()).ok_or("event")?,
        ),
    )?))
}

fn approver(principal: &SealedPrincipal, session: Option<&SessionId>) -> Approver {
    Approver {
        principal: principal.clone(),
        session: session.cloned(),
        input: None,
        woken: false,
        automated: false,
        questions_wait: false,
    }
}

fn input_approver(principal: &SealedPrincipal, session: &SessionId, input: &MessageId) -> Approver {
    Approver {
        principal: principal.clone(),
        session: Some(session.clone()),
        input: Some(input.clone()),
        woken: false,
        automated: false,
        questions_wait: false,
    }
}

#[test]
fn startup_global_forms_require_a_live_location_wide_approver() -> TestResult {
    let hub = hub(8, 8)?;
    let location = LocationRef::new("/work/owned", None)?;
    let owner = principal("approval-owner", "approval-client")?;
    let _observer = hub.subscribe_at(query::EventLocationQuery::Absent)?;
    let session = "ses_approval_owned".parse()?;
    let _session = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, Some(&session))),
    )?;
    assert!(!hub.has_global_form_recipient(&location)?);
    let ui = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    assert!(hub.has_global_form_recipient(&location)?);
    drop(ui);
    assert!(!hub.has_global_form_recipient(&location)?);
    Ok(())
}

#[test]
fn a_sessions_own_form_needs_a_live_ui_for_that_session() -> TestResult {
    let hub = hub(8, 8)?;
    let location = LocationRef::new("/work/owned", None)?;
    let owner = principal("approval-owner", "approval-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let other: SessionId = "ses_approval_other".parse()?;
    let open = |approver| {
        hub.subscribe_approver_at(query::EventLocationQuery::Absent, Some(approver))
            .map_err(|error| error.to_string())
    };
    let input = "msg_approval_turn".parse()?;
    let mut automated = approver(&owner, Some(&session));
    automated.automated = true;
    let _elsewhere = [
        open(approver(&owner, None))?,
        open(approver(&owner, Some(&other)))?,
        open(input_approver(&owner, &session, &input))?,
        open(automated)?,
    ];
    assert!(!hub.has_session_form_recipient(&location, &session)?);
    let ui = open(approver(&owner, Some(&session)))?;
    assert!(hub.has_session_form_recipient(&location, &session)?);
    drop(ui);
    assert!(!hub.has_session_form_recipient(&location, &session)?);
    Ok(())
}

/// Whatever else its viewer may see, an event that is one Session's alone is
/// offered, live or on a resume, to the windows of that Session.
#[test]
fn a_sessions_own_event_is_offered_to_its_windows_alone() -> TestResult {
    let hub = hub(8, 16)?;
    let owner = principal("approval-owner", "approval-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let other: SessionId = "ses_approval_other".parse()?;
    let folder = query::event_location(Some("location%5Bdirectory%5D=/work/owned"))
        .map_err(|_| "interest")?;
    let windows = [
        (true, Some(approver(&owner, Some(&session))), None),
        (true, None, Some(&session)),
        (false, Some(approver(&owner, None)), None),
        (false, Some(approver(&owner, Some(&other))), Some(&other)),
        (false, None, None),
    ];
    let open = |approver: &Option<Approver>, shown: Option<&SessionId>, resume: Option<&str>| {
        let (approver, shown) = (approver.clone(), shown.cloned());
        hub.subscribe_window(folder.clone(), approver, shown, Vec::new(), true, resume)
    };
    let frames = |body: &mut SseBody| {
        let mut frames = Vec::new();
        while let Ok(frame) = body.receiver.try_recv() {
            frames.push(String::from_utf8_lossy(&frame).into_owned());
        }
        frames
    };
    let host = hub.subscribe_host()?;
    let mut live = Vec::new();
    for (_, approver, shown) in &windows {
        live.push(open(approver, *shown, None)?);
    }
    let id = super::super::super::WireId::parse("evt_own_form".into()).ok_or("event")?;
    let event = DogfoodEvent::ServerConnected(ServerConnectedEvent::new(id));
    hub.publish_to_session(&event, &session)?;
    for ((owns, approver, shown), mut body) in windows.iter().zip(live) {
        let sent = frames(&mut body);
        assert_eq!(sent.len(), 1 + usize::from(*owns), "{sent:?}");
        let id = sent[0].lines().find_map(|line| line.strip_prefix("id: "));
        let mut resumed = open(approver, *shown, Some(id.ok_or("id")?))?;
        let replayed = frames(&mut resumed);
        let own = replayed.iter().any(|frame| frame.contains("evt_own_form"));
        assert_eq!(own, *owns, "{replayed:?}");
    }
    host.cancel();
    while let Some(frame) = host.next_frame()? {
        assert!(!String::from_utf8_lossy(&frame).contains("evt_own_form"));
    }
    Ok(())
}

#[tokio::test]
async fn seat01_observers_foreign_owners_clients_sessions_and_locations_do_not_approve(
) -> TestResult {
    let hub = hub(8, 8)?;
    let owner = principal("approval-owner", "approval-client")?;
    let foreign = principal("other-owner", "approval-client")?;
    let other_client = principal("approval-owner", "other-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let permission: PermissionId = "per_approval_owned".parse()?;
    let other_session: SessionId = "ses_approval_other".parse()?;
    let location = LocationRef::new("/work/owned", None)?;
    let _observer = hub.subscribe_at(query::EventLocationQuery::Absent)?;
    let _foreign = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&foreign, None)),
    )?;
    let _client = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&other_client, None)),
    )?;
    let _session = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, Some(&other_session))),
    )?;
    let _location = hub.subscribe_approver_at(
        query::event_location(Some("location%5Bdirectory%5D=%2Fwork%2Fforeign"))
            .map_err(|e| format!("{e:?}"))?,
        Some(approver(&owner, None)),
    )?;
    let watch = hub.watch_approvals(&owner, &session, &permission, None, location.clone())?;
    assert!(
        !watch.available()?,
        "an observer or foreign attachment gained an approver role"
    );
    let first = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, Some(&session))),
    )?;
    let last = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    assert!(
        !watch.available()?,
        "attachment resurrected a prior headless observation"
    );
    let mut watch = hub.watch_approvals(&owner, &session, &permission, None, location)?;
    assert!(watch.available()?);
    drop(first);
    assert!(
        watch.available()?,
        "dropping one of two approvers lost the other"
    );
    drop(last);
    let _reconnected = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    tokio::time::timeout(std::time::Duration::from_millis(100), watch.unavailable()).await??;
    assert!(
        !watch.available()?,
        "last approver drop was missed before awaiting the edge"
    );
    Ok(())
}

#[tokio::test]
async fn seat01_overflow_invalidation_and_capacity_never_leave_an_approver_alive() -> TestResult {
    let hub = hub(1, 1)?;
    let owner = principal("approval-owner", "approval-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let permission: PermissionId = "per_approval_owned".parse()?;
    let location = LocationRef::new("/work", None)?;
    let body = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    assert!(hub
        .subscribe_approver_at(
            query::EventLocationQuery::Absent,
            Some(approver(&owner, None))
        )
        .is_err());
    let mut watch = hub.watch_approvals(&owner, &session, &permission, None, location.clone())?;
    assert!(watch.available()?);
    hub.publish(&DogfoodEvent::ServerConnected(ServerConnectedEvent::new(
        super::super::super::WireId::parse("evt_approval_overflow".into()).ok_or("event")?,
    )))?;
    tokio::time::timeout(std::time::Duration::from_millis(100), watch.unavailable()).await??;
    assert!(!watch.available()?, "overflowed approver survived");
    drop(body);
    let _reconnected = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    assert!(
        !watch.available()?,
        "reconnect resurrected a disconnected observation"
    );
    let mut watch = hub.watch_approvals(&owner, &session, &permission, None, location)?;
    assert!(watch.available()?);
    hub.invalidate();
    tokio::time::timeout(std::time::Duration::from_millis(100), watch.unavailable()).await??;
    assert!(!watch.available()?, "invalidated approver survived");
    Ok(())
}

#[test]
fn seat01_approver_role_requires_one_valid_explicit_authenticated_header() -> TestResult {
    let owner = principal("approval-owner", "approval-client")?;
    let mut request = Request::new(Body::empty());
    request.extensions_mut().insert(owner);
    assert!(Approver::from_request(&request)
        .map_err(|()| "attachment parse")?
        .is_none());
    for value in ["", "true", "ses_has space"] {
        request
            .headers_mut()
            .insert(APPROVER_HEADER, HeaderValue::from_str(value)?);
        assert!(
            Approver::from_request(&request).is_err(),
            "accepted invalid role {value}"
        );
    }
    request.headers_mut().insert(
        APPROVER_HEADER,
        HeaderValue::from_static("ses_approval_owned"),
    );
    assert!(Approver::from_request(&request)
        .map_err(|()| "attachment parse")?
        .is_some());
    request
        .headers_mut()
        .append(APPROVER_HEADER, HeaderValue::from_static("*"));
    assert!(Approver::from_request(&request).is_err());
    request
        .headers_mut()
        .insert(APPROVER_HEADER, HeaderValue::from_static("*"));
    request.extensions_mut().remove::<SealedPrincipal>();
    assert!(Approver::from_request(&request).is_err());
    Ok(())
}

#[tokio::test]
async fn seat01_overlap_handoff_keeps_presence_but_a_gap_is_permanent_and_bounded() -> TestResult {
    let hub = hub(8, 2)?;
    let owner = principal("approval-owner", "approval-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let permission: PermissionId = "per_approval_owned".parse()?;
    let location = LocationRef::new("/work", None)?;
    let first = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    let mut watch = hub.watch_approvals(&owner, &session, &permission, None, location.clone())?;
    let replacement = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    drop(first);
    assert!(
        watch.available()?,
        "overlapping approver handoff created a false gap"
    );
    drop(replacement);
    let _reconnected = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    tokio::time::timeout(std::time::Duration::from_millis(100), watch.unavailable()).await??;
    assert!(
        !watch.available()?,
        "reconnect hid a disconnect before the owner was polled"
    );
    drop(watch);
    let mut watches = Vec::new();
    for _ in 0..MAX_SSE_SUBSCRIBERS {
        watches.push(hub.watch_approvals(&owner, &session, &permission, None, location.clone())?);
    }
    assert!(matches!(
        hub.watch_approvals(&owner, &session, &permission, None, location.clone()),
        Err(SseError::ApprovalWatchBound)
    ));
    let _ = watches.pop();
    assert!(
        hub.watch_approvals(&owner, &session, &permission, None, location)?
            .available()?,
        "dropped observation did not release its bounded slot"
    );
    Ok(())
}

#[test]
fn seat01_decision_fence_orders_disconnect_before_late_reply_and_holds_through_commit() -> TestResult
{
    let hub = hub(8, 2)?;
    let owner = principal("approval-owner", "approval-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let permission: PermissionId = "per_approval_owned".parse()?;
    let body = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    let watch = hub.watch_approvals(
        &owner,
        &session,
        &permission,
        None,
        LocationRef::new("/work", None)?,
    )?;
    hub.with_permission_approval(&owner, &session, &permission, |attached| {
        assert_eq!(attached, Some(true));
        assert!(
            matches!(
                hub.subscribers.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "decision commit was not fenced against subscription membership changes"
        );
    })?;
    drop(body);
    let _reattached = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, None)),
    )?;
    assert!(!watch.available()?);
    hub.with_permission_approval(&owner, &session, &permission, |attached| {
        assert_eq!(
            attached,
            Some(false),
            "late reply escaped a recorded disconnect before the waiter was polled"
        );
    })?;
    let unrelated: PermissionId = "per_http_only".parse()?;
    hub.with_permission_approval(&owner, &session, &unrelated, |attached| {
        assert_eq!(
            attached, None,
            "tool presence rules changed an HTTP-only permission request"
        );
    })?;
    Ok(())
}

#[test]
fn renamed_approver_headers_preserve_old_clients_and_refuse_disagreement() -> TestResult {
    let owner = principal("approval-owner", "approval-client")?;
    let current = "x-grapt-approver";
    let legacy = "x-secode-approver"; // grapt-rename: keep
    for value in ["*", "ses_approval_owned"] {
        for (headers, accepted) in [
            (vec![(legacy, value)], true),
            (vec![(current, value)], true),
            (vec![(current, value), (legacy, value)], true),
            (vec![(current, value), (legacy, "ses_other")], false),
            (vec![(current, value), (current, "ses_other")], false),
            (vec![(legacy, value), (legacy, "ses_other")], false),
            (
                vec![(current, value), (legacy, value), (legacy, "ses_other")],
                false,
            ),
            (
                vec![(current, value), (legacy, value), (legacy, value)],
                false,
            ),
        ] {
            let mut request = Request::new(Body::empty());
            request.extensions_mut().insert(owner.clone());
            for (name, value) in headers {
                request
                    .headers_mut()
                    .append(name, HeaderValue::from_str(value)?);
            }
            let parsed = Approver::from_request(&request);
            let nobody = TurnOwner::default();
            if accepted {
                let role = parsed
                    .map_err(|()| "valid approver refused")?
                    .ok_or("approver absent")?;
                assert!(role.matches(&owner, &"ses_approval_owned".parse()?, &nobody));
                assert_eq!(
                    role.matches(&owner, &"ses_other".parse()?, &nobody),
                    value == "*"
                );
            } else {
                assert!(
                    parsed.is_err(),
                    "conflicting approver headers granted a role"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn approver_input_header_requires_one_valid_message_id_on_a_session_approver() -> TestResult {
    let owner = principal("approval-owner", "approval-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let input_a: MessageId = "msg_turn_a".parse()?;
    let input_b: MessageId = "msg_turn_b".parse()?;

    let mut request = Request::new(Body::empty());
    request.extensions_mut().insert(owner.clone());
    request.headers_mut().insert(
        APPROVER_HEADER,
        HeaderValue::from_static("ses_approval_owned"),
    );
    request.headers_mut().insert(
        APPROVER_INPUT_HEADER,
        HeaderValue::from_static("msg_turn_a"),
    );
    let scoped = Approver::from_request(&request)
        .map_err(|()| "valid scoped approver refused")?
        .ok_or("scoped approver absent")?;
    assert!(scoped.matches(&owner, &session, &Some(input_a).into()));
    assert!(!scoped.matches(&owner, &session, &Some(input_b).into()));
    assert!(!scoped.matches(&owner, &session, &TurnOwner::default()));

    for bad_headers in [
        vec![(APPROVER_INPUT_HEADER, "msg_turn_a")],
        vec![
            (APPROVER_HEADER, "*"),
            (APPROVER_INPUT_HEADER, "msg_turn_a"),
        ],
        vec![
            (APPROVER_HEADER, "ses_approval_owned"),
            (APPROVER_INPUT_HEADER, "not-a-message-id"),
        ],
        vec![
            (APPROVER_HEADER, "ses_approval_owned"),
            (APPROVER_INPUT_HEADER, "msg_turn_a"),
            (APPROVER_INPUT_HEADER, "msg_turn_a"),
        ],
        vec![(APPROVER_QUESTIONS_HEADER, "wait")],
        vec![
            (APPROVER_HEADER, "ses_approval_owned"),
            (APPROVER_QUESTIONS_HEADER, "later"),
        ],
        vec![
            (APPROVER_HEADER, "ses_approval_owned"),
            (APPROVER_QUESTIONS_HEADER, "wait"),
            (APPROVER_QUESTIONS_HEADER, "wait"),
        ],
        vec![(APPROVER_WOKEN_HEADER, "*")],
        vec![
            (APPROVER_HEADER, "ses_approval_owned"),
            (APPROVER_WOKEN_HEADER, "ses_approval_owned"),
        ],
        vec![
            (APPROVER_HEADER, "ses_approval_owned"),
            (APPROVER_INPUT_HEADER, "msg_turn_a"),
            (APPROVER_WOKEN_HEADER, "ses_other"),
        ],
    ] {
        let mut bad = Request::new(Body::empty());
        bad.extensions_mut().insert(owner.clone());
        for (name, value) in bad_headers {
            bad.headers_mut()
                .append(name, HeaderValue::from_str(value)?);
        }
        assert!(
            Approver::from_request(&bad).is_err(),
            "an invalid approver attachment was accepted"
        );
    }
    Ok(())
}

#[test]
fn only_the_approver_of_a_turn_keeps_its_questions_within_it() -> TestResult {
    let hub = hub(8, 8)?;
    let owner = principal("approval-owner", "approval-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let (turn, later): (MessageId, MessageId) = ("msg_turn_a".parse()?, "msg_turn_b".parse()?);
    let mut request = Request::new(Body::empty());
    request.extensions_mut().insert(owner.clone());
    for (name, value) in [
        (APPROVER_HEADER, "ses_approval_owned"),
        (APPROVER_INPUT_HEADER, "msg_turn_a"),
        (APPROVER_QUESTIONS_HEADER, "wait"),
    ] {
        request
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    let waiting = Approver::from_request(&request).map_err(|()| "valid approver refused")?;
    let open = |approver| hub.subscribe_approver_at(query::EventLocationQuery::Absent, approver);
    let _window = open(Some(approver(&owner, Some(&session))))?;
    let watch = |input: &MessageId| {
        hub.watch_approvals(
            &owner,
            &session,
            &"per_question"
                .parse()
                .map_err(|_| SseError::RegistryUnavailable)?,
            Some(input.clone()),
            LocationRef::new("/work/owned", None).map_err(|_| SseError::RegistryUnavailable)?,
        )
    };
    assert!(!watch(&turn)?.questions_wait()?, "a window follows them");
    let prompt = open(waiting)?;
    assert!(watch(&turn)?.questions_wait()?);
    assert!(!watch(&later)?.questions_wait()?, "another turn's client");
    drop(prompt);
    assert!(!watch(&turn)?.questions_wait()?);
    Ok(())
}

#[tokio::test]
async fn queued_prompt_approver_does_not_hold_an_earlier_turns_orphaned_permission() -> TestResult {
    let hub = hub(8, 8)?;
    let owner = principal("approval-owner", "approval-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let permission: PermissionId = "per_turn_a".parse()?;
    let input_a: MessageId = "msg_turn_a".parse()?;
    let input_b: MessageId = "msg_turn_b".parse()?;
    let location = LocationRef::new("/work/owned", None)?;

    let first = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(input_approver(&owner, &session, &input_a)),
    )?;
    let _queued = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(input_approver(&owner, &session, &input_b)),
    )?;

    let mut watch_a = hub.watch_approvals(
        &owner,
        &session,
        &permission,
        Some(input_a.clone()),
        location.clone(),
    )?;
    assert!(watch_a.available()?);

    // Dropping turn A's approver must mark turn A's permission unavailable even
    // while turn B's queued prompt stream remains connected on the same Session.
    drop(first);
    tokio::time::timeout(std::time::Duration::from_millis(100), watch_a.unavailable()).await??;
    assert!(!watch_a.available()?);

    // Turn B's own permission still sees turn B's live approver.
    let perm_b: PermissionId = "per_turn_b".parse()?;
    let watch_b = hub.watch_approvals(
        &owner,
        &session,
        &perm_b,
        Some(input_b.clone()),
        location.clone(),
    )?;
    assert!(watch_b.available()?);

    // An input-scoped subscriber never keeps an unowned permission alive,
    // whereas a session-wide approver still does.
    let perm_unowned: PermissionId = "per_unowned".parse()?;
    let watch_unowned =
        hub.watch_approvals(&owner, &session, &perm_unowned, None, location.clone())?;
    assert!(!watch_unowned.available()?);

    let _session_wide = hub.subscribe_approver_at(
        query::EventLocationQuery::Absent,
        Some(approver(&owner, Some(&session))),
    )?;
    let watch_with_tui =
        hub.watch_approvals(&owner, &session, &permission, Some(input_a), location)?;
    assert!(watch_with_tui.available()?);
    Ok(())
}

/// An idle window approves for the turns its Session was woken for, whoever
/// prompted last, and never holds a prompt's own turn open.
#[tokio::test]
async fn an_idle_window_approves_woken_turns_and_no_prompts_turn() -> TestResult {
    let hub = hub(8, 8)?;
    let owner = principal("approval-owner", "approval-client")?;
    let session: SessionId = "ses_approval_owned".parse()?;
    let prompt: MessageId = "msg_turn_a".parse()?;
    let location = LocationRef::new("/work/owned", None)?;
    let mut request = Request::new(Body::empty());
    request.extensions_mut().insert(owner.clone());
    for (name, value) in [
        (APPROVER_WOKEN_HEADER, "ses_approval_owned"),
        (APPROVER_QUESTIONS_HEADER, "wait"),
    ] {
        request
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    let idle = Approver::from_request(&request).map_err(|()| "valid approver refused")?;
    let open = |approver| hub.subscribe_approver_at(query::EventLocationQuery::Absent, approver);
    let watch = |permission: &str, woken| {
        let owned = TurnOwner {
            input: Some(prompt.clone()),
            woken,
        };
        let permission = permission.parse().map_err(|_| "permission")?;
        hub.watch_approvals(&owner, &session, &permission, owned, location.clone())
            .map_err(|_| "watch")
    };
    let idle = open(idle)?;
    let prompting = open(Some(input_approver(&owner, &session, &prompt)))?;
    let mut prompted = watch("per_prompted", false)?;
    assert!(prompted.available()? && !prompted.questions_wait()?);
    drop(prompting);
    tokio::time::timeout(std::time::Duration::from_secs(1), prompted.unavailable()).await??;

    let mut woken = watch("per_woken", true)?;
    assert!(woken.available()? && woken.questions_wait()?);
    assert!(
        !hub.has_session_form_recipient(&location, &session)?,
        "an idle window presents no forms"
    );
    drop(idle);
    tokio::time::timeout(std::time::Duration::from_secs(1), woken.unavailable()).await??;
    Ok(())
}
