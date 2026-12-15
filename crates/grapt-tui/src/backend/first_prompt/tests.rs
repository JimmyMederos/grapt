use super::*;
use crate::backend::CommandId;
use grapt_client::{
    transport::{FramePoll, Transport, TransportError, WireRequest, WireResponse},
    Bounds, CatalogOperation, ContractDouble, McpOperation, Operation, SessionOperation,
};
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug)]
struct Peer {
    inner: ContractDouble,
    held: Option<WireRequest>,
    release: bool,
    failed_readback: Option<bool>,
    selections: usize,
    creates: usize,
    prompts: Vec<String>,
    startup_prompts: usize,
    lose_prompt_reply: bool,
    prompt_images: Vec<Vec<String>>,
    content_calls: usize,
    preparation: PreparationBehavior,
}

#[derive(Debug, Default)]
struct PreparationBehavior {
    hold_readback: bool,
    refuse_create: bool,
    refuse_policy: bool,
}
impl Peer {
    /// The double's MCP content answer: a pin is acknowledged, and anything
    /// else returns the same user content.
    fn mcp_content(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        self.content_calls += 1;
        let catalog = WireRequest::new_typed::<SessionWireId>(
            Operation::Catalog(CatalogOperation::CommandInspect),
            None,
            None,
        )
        .map_err(|_| TransportError::NotConnected)?
        .with_query("location[directory]", "/work/project-a");
        let response = self.inner.call(&catalog)?;
        let catalog: serde_json::Value =
            serde_json::from_slice(&response.body).map_err(|_| TransportError::NotConnected)?;
        let pin = request
            .body()
            .is_some_and(|body| body.windows(12).any(|part| part == b"pin_resource"));
        if pin {
            return Ok(WireResponse {
                status: 200,
                body: serde_json::json!({"kind":"subscription",
                    "location":catalog["location"], "notice":"Resource pinned."})
                .to_string()
                .into_bytes(),
            });
        }
        Ok(WireResponse {
            status: 200,
            body: serde_json::json!({"kind":"user_content", "location":catalog["location"],
                "content":{"text":"MCP user context","files":[]}})
            .to_string()
            .into_bytes(),
        })
    }
}
impl Transport for Peer {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        if request.operation() == Operation::Mcp(McpOperation::Content) {
            return self.mcp_content(request);
        }
        if request.operation() == Operation::Session(SessionOperation::Create) {
            self.creates += 1;
            if self.preparation.refuse_create {
                return Ok(WireResponse {
                    status: 503,
                    body: Vec::new(),
                });
            }
        }
        if request.operation() == Operation::Session(SessionOperation::PresetSelect) {
            self.selections += 1;
        }
        if request.operation() == Operation::Session(SessionOperation::PresetGet) {
            if let Some(malformed) = self.failed_readback {
                return Ok(WireResponse {
                    status: if malformed { 200 } else { 503 },
                    body: if malformed {
                        b"{}".to_vec()
                    } else {
                        Vec::new()
                    },
                });
            }
        }
        if request.operation() == Operation::Session(SessionOperation::PresetSelect)
            && self.preparation.refuse_policy
        {
            return Ok(WireResponse {
                status: 403,
                body: Vec::new(),
            });
        }
        if request.operation() == Operation::Session(SessionOperation::Prompt) {
            assert!(self.prompts.len() < 8, "fixture prompt bound");
            let prompt = grapt_client::wire::decode_prompt(
                request.body().ok_or(TransportError::NotConnected)?,
            )
            .map_err(|_| TransportError::NotConnected)?;
            let body: serde_json::Value =
                serde_json::from_slice(request.body().ok_or(TransportError::NotConnected)?)
                    .map_err(|_| TransportError::NotConnected)?;
            if body
                .pointer("/metadata/origin")
                .and_then(serde_json::Value::as_str)
                == Some("seat-startup")
            {
                self.startup_prompts += 1;
            }
            self.prompt_images.push(
                body.get("files")
                    .and_then(serde_json::Value::as_array)
                    .map(|files| {
                        files
                            .iter()
                            .filter_map(|file| {
                                file.get("name")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_owned)
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            );
            self.prompts.push(prompt);
        }
        let mut result = self.inner.call(request);
        if matches!(
            request.operation(),
            Operation::Catalog(CatalogOperation::CommandList)
                | Operation::Catalog(CatalogOperation::CommandInspect)
        ) {
            let response = result.as_mut().map_err(|_| TransportError::NotConnected)?;
            let mut body: serde_json::Value =
                serde_json::from_slice(&response.body).map_err(|_| TransportError::NotConnected)?;
            body["data"] = serde_json::json!([{"command":{"name":"review","description":"Review","template":"Review $ARGUMENTS"},"origin":"builtin","source":"Grapt built-in"},{"command":{"name":"mcp__book__review","description":"Review","template":""},"origin":"mcp","source":"MCP book","mcp":{"server":"book","name":"review","arguments":[]}}]);
            response.body = serde_json::to_vec(&body).map_err(|_| TransportError::NotConnected)?;
        }
        if request.operation() == Operation::Session(SessionOperation::Prompt)
            && std::mem::take(&mut self.lose_prompt_reply)
        {
            return Err(TransportError::AfterSend {
                reason: "fixture lost reply".into(),
            });
        }
        result
    }
}
impl Connection for Peer {
    fn resubscribe(&mut self) {
        self.inner.resubscribe();
    }
    fn subscribed(&self) -> bool {
        true
    }
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        Ok(FramePoll::Idle)
    }
    fn begin_read(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        if matches!(
            request.operation(),
            Operation::Session(SessionOperation::PresetGet)
                | Operation::Session(SessionOperation::PresetSelect)
        ) {
            assert!(self.held.is_none(), "one HTTP owner");
            self.held = Some(request.clone());
            Ok(None)
        } else {
            self.call(request).map(Some)
        }
    }
    fn poll_read(&mut self) -> Result<Option<WireResponse>, TransportError> {
        if !self.release
            || (self.preparation.hold_readback
                && self.held.as_ref().is_some_and(|request| {
                    request.operation() == Operation::Session(SessionOperation::PresetGet)
                }))
        {
            return Ok(None);
        }
        let request = self.held.take().ok_or(TransportError::NotConnected)?;
        self.call(&request).map(Some)
    }
    fn cancel_read(&mut self) {
        self.held = None;
    }
    fn begin_operator(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        assert!(self.held.is_none(), "one HTTP owner");
        self.held = Some(request.clone());
        Ok(None)
    }
    fn poll_operator(&mut self) -> Result<Option<WireResponse>, TransportError> {
        if !self.release {
            return Ok(None);
        }
        let request = self.held.take().ok_or(TransportError::NotConnected)?;
        self.call(&request).map(Some)
    }
}

fn client() -> Result<Client<Peer>, Box<dyn std::error::Error>> {
    let mut client = Client::new(
        Peer {
            inner: ContractDouble::new(),
            held: None,
            release: false,
            preparation: PreparationBehavior {
                hold_readback: false,
                refuse_create: false,
                refuse_policy: false,
            },

            failed_readback: None,
            selections: 0,
            creates: 0,
            prompts: Vec::new(),
            startup_prompts: 0,
            lose_prompt_reply: false,
            prompt_images: Vec::new(),
            content_calls: 0,
        },
        Bounds::PRODUCTION,
    );
    client.offer_directory("/work/project-a")?;
    crate::backend::setup::attach_now(&mut client, None)?;
    let agent = client.agents().first().ok_or("agent")?.id.clone();
    client.select_agent(&agent)?;
    let model = client.models().first().ok_or("model")?.clone();
    client.select_model(&model)?;
    client.set_launch_preset(Some(grapt_client::preset::Preset::Author));
    Ok(client)
}

fn submit_now(
    submissions: &mut Submissions,
    client: &mut Client<Peer>,
    text: String,
    startup: bool,
    origin: CommandId,
) -> Dispatch {
    let mut dispatched = submissions.submit(client, text, startup, origin);
    if let Some(notice) = submissions.send_ready(client) {
        dispatched.notice = notice;
    }
    dispatched
}

fn submit_image_now(
    submissions: &mut Submissions,
    client: &mut Client<Peer>,
    prompt: crate::images::Prompt,
    origin: CommandId,
) -> Dispatch {
    let mut dispatched = submissions.submit_image(client, prompt, origin);
    if let Some(notice) = submissions.send_ready(client) {
        dispatched.notice = notice;
    }
    dispatched
}

fn advance_now(submissions: &mut Submissions, client: &mut Client<Peer>) -> Option<String> {
    let notice = submissions.advance(client);
    submissions.send_ready(client).or(notice)
}

#[test]
fn first_enter_waits_for_confirmed_policy_then_submits_exactly_once() -> TestResult {
    let mut client = client()?;
    let mut submissions = Submissions::default();
    submit_now(
        &mut submissions,
        &mut client,
        "first task".into(),
        false,
        CommandId::TEST,
    );
    assert!(submissions.preparing());
    assert_eq!(client.peer_mut().creates, 1);
    assert!(client.peer_mut().prompts.is_empty());
    for _ in 0..3 {
        client.pump()?;
        assert!(advance_now(&mut submissions, &mut client).is_none());
    }
    client.peer_mut().release = true;
    client.peer_mut().preparation.hold_readback = true;
    for _ in 0..3 {
        client.pump()?;
        assert!(advance_now(&mut submissions, &mut client).is_none());
    }
    assert!(client.peer_mut().prompts.is_empty());
    client.peer_mut().preparation.hold_readback = false;
    for _ in 0..4 {
        client.pump()?;
        advance_now(&mut submissions, &mut client);
    }
    let expected = crate::backend::SubmissionSettlement::Accepted(
        client.selected().cloned().ok_or("selected")?,
    );
    assert_eq!(
        submissions.outcome.clone().map(|(_, outcome)| outcome),
        Some(("first task".into(), expected, true))
    );
    assert_eq!(client.peer_mut().prompts, ["first task"]);
    assert_eq!(client.peer_mut().creates, 1);
    client.enable_commands();
    client.refresh_commands();
    for _ in 0..4 {
        client.pump()?;
    }
    client.peer_mut().release = false;
    submit_now(
        &mut submissions,
        &mut client,
        "/mcp__book__review".into(),
        false,
        CommandId::TEST,
    );
    assert!(client.mcp_content_pending());
    assert!(advance_now(&mut submissions, &mut client).is_none());
    assert!(client.mcp_content_pending());
    assert!(submissions.command.is_none());
    assert_eq!(client.peer_mut().content_calls, 0);
    submissions.outcome.take().map(|(_, outcome)| outcome);
    submit_now(
        &mut submissions,
        &mut client,
        "/mcp verbose".into(),
        false,
        CommandId::TEST,
    );
    assert_eq!(
        submissions.outcome.take().map(|(_, outcome)| outcome),
        Some((
            "/mcp verbose".into(),
            crate::backend::SubmissionSettlement::Refused(None),
            true,
        ))
    );
    assert!(submissions.operator.is_some());
    assert!(client.mcp_content_pending());
    assert_pending_operator_keeps_image(&mut client, &mut submissions)?;
    Ok(())
}

fn assert_pending_operator_keeps_image(
    client: &mut Client<Peer>,
    submissions: &mut Submissions,
) -> TestResult {
    let file = serde_json::from_value(serde_json::json!({
        "uri":"data:image/png;base64,AA==", "name":"kept.png"
    }))?;
    submit_image_now(
        submissions,
        client,
        crate::images::Prompt {
            text: "/mcps".into(),
            files: vec![file],
        },
        CommandId::TEST,
    );
    assert_eq!(
        submissions.outcome.take().map(|(_, outcome)| outcome),
        Some((
            "/mcps".into(),
            crate::backend::SubmissionSettlement::Refused(None),
            true,
        ))
    );
    assert_eq!(
        submissions.image_result.take(),
        Some((CommandId::TEST, Settlement::Rejected))
    );
    assert!(submissions.operator.is_some());
    assert!(client.mcp_content_pending());
    assert_eq!(client.peer_mut().content_calls, 0);
    client.peer_mut().release = true;
    advance_now(submissions, client);
    assert_eq!(
        client.peer_mut().prompts.last().map(String::as_str),
        Some("MCP user context")
    );
    assert!(
        !submissions.preparing(),
        "no unrelated wake is required after content completes"
    );
    Ok(())
}

#[test]
fn literal_command_keeps_its_original_draft_completion_during_preparation() -> TestResult {
    let mut client = client()?;
    let mut submissions = Submissions::default();
    submit_now(
        &mut submissions,
        &mut client,
        "//literal".into(),
        false,
        CommandId::TEST,
    );
    assert!(submissions.preparing());
    assert!(submissions.command.is_none());
    client.peer_mut().release = true;
    for _ in 0..4 {
        client.pump()?;
        advance_now(&mut submissions, &mut client);
    }
    let (_, done) = submissions.command.ok_or("command result")?;
    assert!(done.consume);
    assert_eq!(done.text, "//literal");
    assert_eq!(client.peer_mut().prompts, ["/literal"]);
    Ok(())
}

#[test]
fn refused_creation_or_policy_retains_the_draft_without_a_prompt_retry() -> TestResult {
    for creation in [true, false] {
        let mut client = client()?;
        client.peer_mut().preparation.refuse_create = creation;
        client.peer_mut().preparation.refuse_policy = !creation;
        let mut submissions = Submissions::default();
        submit_now(
            &mut submissions,
            &mut client,
            "retained task".into(),
            false,
            CommandId::TEST,
        );
        client.peer_mut().release = true;
        for _ in 0..4 {
            client.pump()?;
            advance_now(&mut submissions, &mut client);
        }
        assert!(matches!(
            submissions.outcome.clone().map(|(_, outcome)| outcome),
            Some((text, crate::backend::SubmissionSettlement::Refused(_), true))
                if text == "retained task"
        ));
        assert!(!submissions.preparing());
        assert!(client.peer_mut().prompts.is_empty());
        assert_eq!(client.peer_mut().creates, 1);
    }
    Ok(())
}

#[test]
fn session_navigation_cancels_preparation_without_sending_the_old_prompt() -> TestResult {
    let mut client = client()?;
    let mut submissions = Submissions::default();
    submit_now(
        &mut submissions,
        &mut client,
        "old task".into(),
        false,
        CommandId::TEST,
    );
    let first = client.selected().cloned().ok_or("first Session")?;
    let other = client.create_session()?;
    assert_ne!(first, other);
    advance_now(&mut submissions, &mut client);
    assert!(matches!(
        submissions.outcome.clone().map(|(_, outcome)| outcome),
        Some((text, crate::backend::SubmissionSettlement::Refused(Some(_)), true))
            if text == "old task"
    ));
    assert!(!submissions.preparing());
    assert!(client.peer_mut().prompts.is_empty());
    Ok(())
}

#[test]
fn failed_or_malformed_policy_readback_keeps_the_first_draft_unsent() -> TestResult {
    for malformed in [false, true] {
        let mut client = client()?;
        let mut submissions = Submissions::default();
        submit_now(
            &mut submissions,
            &mut client,
            "readback task".into(),
            false,
            CommandId::TEST,
        );
        client.peer_mut().failed_readback = Some(malformed);
        client.peer_mut().release = true;
        let mut failure = None;
        for _ in 0..4 {
            client.pump()?;
            if let Some(notice) = advance_now(&mut submissions, &mut client) {
                failure = Some(notice);
            }
        }
        assert_eq!(client.peer_mut().selections, 1);
        assert_eq!(client.peer_mut().creates, 1);
        assert!(matches!(
            submissions.outcome.clone().map(|(_, outcome)| outcome),
            Some((text, crate::backend::SubmissionSettlement::Refused(_), true))
                if text == "readback task"
        ));
        assert!(!submissions.preparing());
        assert!(client.peer_mut().prompts.is_empty());
        let notice = failure.ok_or("readback failure notice")?;
        assert_ne!(notice, "Connected");
        assert!(!ready(&client, crate::launch::Readiness::Ready));
        assert!(client.peer_mut().prompts.is_empty());
    }
    Ok(())
}

#[test]
fn waiting_startup_keeps_its_origin_and_never_consumes_the_human_editor() -> TestResult {
    let mut client = client()?;
    let mut submissions = Submissions::default();
    submit_now(
        &mut submissions,
        &mut client,
        "automated startup".into(),
        true,
        CommandId::TEST,
    );
    assert!(submissions.preparing());
    client.peer_mut().release = true;
    for _ in 0..4 {
        client.pump()?;
        advance_now(&mut submissions, &mut client);
    }
    let expected = crate::backend::SubmissionSettlement::Accepted(
        client.selected().cloned().ok_or("selected")?,
    );
    assert_eq!(
        submissions.outcome.clone().map(|(_, outcome)| outcome),
        Some(("automated startup".into(), expected, false))
    );
    assert_eq!(client.peer_mut().prompts, ["automated startup"]);
    assert_eq!(client.peer_mut().startup_prompts, 1);
    Ok(())
}

#[test]
fn uncertain_image_retry_settles_only_the_original_images_after_an_edited_enter() -> TestResult {
    use crate::images::Images;
    let mut client = client()?;
    let mut submissions = Submissions::default();
    let mut images = Images::default();
    images.add(test_attachment("original.png")?)?;
    client.peer_mut().lose_prompt_reply = true;
    submit_image_now(
        &mut submissions,
        &mut client,
        images.submission("original".into())?,
        CommandId::TEST,
    );
    images.sent(CommandId::TEST);
    client.peer_mut().release = true;
    for _ in 0..4 {
        client.pump()?;
        advance_now(&mut submissions, &mut client);
    }
    assert!(client.has_unconfirmed_prompt());
    let (ticket, result) = submissions
        .image_result
        .take()
        .ok_or("uncertain image outcome")?;
    assert!(!images.settle(ticket, result));
    let session_a = client.selected().cloned().ok_or("session A")?;
    images.add(test_attachment("new.png")?)?;
    submit_image_now(
        &mut submissions,
        &mut client,
        images.submission("edited".into())?,
        CommandId::TEST,
    );
    images.sent(CommandId::TEST);
    let (ticket, result) = submissions
        .image_result
        .take()
        .ok_or("rejected edit outcome")?;
    assert!(!images.settle(ticket, result));
    assert_eq!(client.peer_mut().prompts, ["original"]);
    for command in ["/status", "/new"] {
        let dispatched = submit_image_now(
            &mut submissions,
            &mut client,
            images.submission(command.into())?,
            CommandId::TEST,
        );
        images.sent(CommandId::TEST);
        // A read settles on the lane; any other command in the holder.
        let done = match dispatched.planned {
            Some(done) => Submissions::send_staged(&mut client, done),
            None => submissions.command.take().map(|(_, done)| done),
        };
        assert!(done.ok_or("read-only command")?.consume);
        let (ticket, result) = submissions
            .image_result
            .take()
            .ok_or("command image outcome")?;
        assert!(!images.settle(ticket, result));
    }
    assert_ne!(client.selected(), Some(&session_a));
    client.peer_mut().lose_prompt_reply = true;
    submit_image_now(
        &mut submissions,
        &mut client,
        images.submission("session B".into())?,
        CommandId::TEST,
    );
    images.sent(CommandId::TEST);
    let (ticket, result) = submissions
        .image_result
        .take()
        .ok_or("conflicting session outcome")?;
    assert!(!images.settle(ticket, result));
    assert_eq!(client.peer_mut().prompts, ["original"]);
    assert!(!client.has_unconfirmed_prompt());
    client.peer_mut().lose_prompt_reply = false;
    client.resume_session(&session_a)?;
    for _ in 0..4 {
        client.pump()?;
    }
    let retry = client.retry_prompt("edited");
    assert_eq!(retry, Ok(false));
    submissions.retry_result(client.selected(), retry.is_ok());
    let (ticket, result) = submissions
        .image_result
        .take()
        .ok_or("retry image outcome")?;
    assert!(images.settle(ticket, result));
    assert_eq!(client.peer_mut().prompts, ["original", "original"]);
    let remaining = images.submission("edited".into())?;
    assert_eq!(remaining.files.len(), 1);
    assert_eq!(
        serde_json::to_value(&remaining.files)?[0]["name"],
        "new.png"
    );
    assert_following_image_commands(&mut client, &mut submissions, &mut images)?;
    Ok(())
}

fn test_attachment(name: &str) -> TestResult<crate::images::Attachment> {
    let pixels = grapt_image::prepare_rgba(2, 2, vec![255; 16])?;
    Ok(crate::images::prepared(name.into(), pixels)?)
}

fn assert_following_image_commands(
    client: &mut Client<Peer>,
    submissions: &mut Submissions,
    images: &mut crate::images::Images,
) -> TestResult {
    client.enable_commands();
    client.refresh_commands();
    for _ in 0..4 {
        client.pump()?;
    }
    for command in ["//literal", "/init", "/review changes"] {
        submit_image_now(
            submissions,
            client,
            images.submission(command.into())?,
            CommandId::TEST,
        );
        images.sent(CommandId::TEST);
        for _ in 0..4 {
            client.pump()?;
            advance_now(submissions, client);
        }
        let (ticket, result) = submissions
            .image_result
            .take()
            .ok_or("slash image outcome")?;
        assert!(images.settle(ticket, result), "{command}");
        let completion = submissions
            .command
            .take()
            .map(|(_, done)| done)
            .ok_or("slash completion")?;
        assert!(completion.consume);
        assert!(completion.replacement.is_none());
        assert_eq!(completion.session.as_ref(), client.selected());
        assert_eq!(
            client.peer_mut().prompt_images.last(),
            Some(&vec!["new.png".to_string()])
        );
        images.add(test_attachment("new.png")?)?;
    }
    for command in ["/mcp__book__review", "/mcp read book docs://guide"] {
        submit_image_now(
            submissions,
            client,
            images.submission(command.into())?,
            CommandId::TEST,
        );
        images.sent(CommandId::TEST);
        let (ticket, result) = submissions.image_result.take().ok_or("MCP image outcome")?;
        assert!(!images.settle(ticket, result));
        let done = submissions
            .command
            .take()
            .map(|(_, done)| done)
            .ok_or("MCP refusal")?;
        assert!(!done.consume);
        assert!(!client.operator_request_pending());
        assert_eq!(client.peer_mut().content_calls, 0);
        assert_eq!(images.submission("kept".into())?.files.len(), 1);
    }
    Ok(())
}

#[test]
fn a_command_prompt_held_for_launch_permissions_keeps_its_prepared_files() -> TestResult {
    let mut client = client()?;
    client.create_session()?;
    let mut done = commands::Completion::new("/mcp__book__review");
    done.prepared_files = serde_json::from_value(serde_json::json!([
        {"uri":"data:image/png;base64,AA==", "name":"resource.png"}
    ]))?;
    let mut submissions = Submissions::default();
    let draft = crate::backend::delivery::Draft::new(
        &client,
        "MCP user context".into(),
        Some(done),
        false,
        Vec::new(),
        (false, CommandId::TEST),
    );
    submissions.hold(&client, draft);
    assert!(submissions.preparing(), "the prompt waits for its policy");
    client.peer_mut().release = true;
    for _ in 0..4 {
        client.pump()?;
        advance_now(&mut submissions, &mut client);
    }
    assert_eq!(client.peer_mut().prompts, ["MCP user context"]);
    assert_eq!(
        client.peer_mut().prompt_images.last(),
        Some(&vec!["resource.png".to_owned()])
    );
    Ok(())
}

#[test]
fn a_delivery_whose_session_changes_before_its_checks_settle_sends_nothing() -> TestResult {
    use crate::backend::{delivery, step::Turn};
    use grapt_client::Accepted;
    let mut client = client()?;
    client.set_launch_preset(None);
    let session = client.create_session()?;
    let bound = delivery::Delivery::new(
        (session, client.selection_stamp()),
        "bound to the first Session".into(),
        None,
        false,
        Vec::new(),
        (false, CommandId::TEST),
    );
    let Turn::Step(flow, Ok(Accepted::Next(permissions))) = delivery::begin(&mut client, bound)
    else {
        return Err("the delivery did not ask for permissions".into());
    };
    let response = client.peer_mut().call(&permissions.request);
    let Accepted::Done(done) = client.accept(permissions, response)? else {
        return Err("the permission read did not settle".into());
    };
    let Turn::Step(flow, Ok(Accepted::Next(forms))) = flow.advance(&mut client, Ok(done)) else {
        return Err("the delivery did not ask for forms".into());
    };
    client.create_session()?;
    let response = client.peer_mut().call(&forms.request);
    let answer = client
        .accept(forms, response)
        .map(|_| grapt_client::Done::Applied);
    assert!(answer.is_err(), "forms of the old Session were applied");
    let Turn::Settle(delivered) = flow.advance(&mut client, answer) else {
        return Err("the delivery went on after the Session changed".into());
    };
    assert!(delivered.result.is_err());
    assert!(client.peer_mut().prompts.is_empty());
    Ok(())
}

#[test]
fn a_prompt_accepted_before_the_selection_moves_is_reported_accepted() -> TestResult {
    use crate::backend::{delivery, step::Turn};
    use grapt_client::Accepted;
    let mut client = client()?;
    client.set_launch_preset(None);
    let session = client.create_session()?;
    let bound = delivery::Delivery::new(
        (session, client.selection_stamp()),
        "accepted before the move".into(),
        None,
        false,
        Vec::new(),
        (false, CommandId::TEST),
    );
    let mut turn = delivery::begin(&mut client, bound);
    let delivered = loop {
        let (flow, call) = match turn {
            Turn::Settle(delivered) => break delivered,
            Turn::Step(flow, Ok(Accepted::Next(call))) => (flow, call),
            Turn::Step(_, other) => return Err(format!("unexpected step: {other:?}").into()),
        };
        let prompt = call.writes();
        let response = client.peer_mut().call(&call.request);
        let done = match client.accept(call, response)? {
            Accepted::Done(done) => done,
            Accepted::Next(_) => return Err("the step did not settle".into()),
        };
        if prompt {
            // The service already has the prompt when the selection moves.
            client.create_session()?;
        }
        turn = flow.advance(&mut client, Ok(done));
    };
    assert!(delivered.result.is_ok(), "{:?}", delivered.result);
    assert_eq!(client.peer_mut().prompts, ["accepted before the move"]);
    Ok(())
}

/// A Session holding an unconfirmed image prompt, then another selected.
fn held_elsewhere() -> Result<(Client<Peer>, SessionWireId), Box<dyn std::error::Error>> {
    let mut client = client()?;
    client.set_launch_preset(None);
    let held = client.create_session()?;
    let files: Vec<grapt_api::wire::PromptInputFileAttachmentDto> = serde_json::from_value(
        serde_json::json!([{"uri":"data:image/png;base64,AA==", "name":"held.png"}]),
    )?;
    client.peer_mut().lose_prompt_reply = true;
    assert!(client.submit_prompt_with_files("held", &files).is_err());
    assert!(client.has_unconfirmed_prompt());
    client.create_session()?;
    assert!(!client.has_unconfirmed_prompt());
    Ok((client, held))
}

fn delivered_to(
    session: &SessionWireId,
    image: bool,
    result: Result<(), ClientError>,
) -> Delivered {
    let delivery = Delivery::new(
        (session.clone(), grapt_client::SelectionStamp::default()),
        "held".into(),
        None,
        false,
        Vec::new(),
        (image, CommandId::TEST),
    );
    Delivered { delivery, result }
}

#[test]
fn a_settled_prompt_is_judged_by_its_own_session_after_the_selection_moves() -> TestResult {
    let (client, held) = held_elsewhere()?;
    let mut submissions = Submissions::default();
    let settled = delivered_to(&held, true, Err(ClientError::Unconfirmed));
    let (_, started) = submissions.delivered(&client, settled);
    assert_eq!(
        submissions.image_result,
        Some((CommandId::TEST, Settlement::Unconfirmed))
    );
    assert_eq!(started.as_ref(), Some(&held));
    Ok(())
}

#[test]
fn an_earlier_prompt_confirmed_while_quitting_counts_as_started() -> TestResult {
    let mut client = client()?;
    let session = client.create_session()?;
    let mut submissions = Submissions::default();
    let settled = delivered_to(&session, false, Err(ClientError::EarlierSubmitted));
    let (_, started) = submissions.delivered(&client, settled);
    assert_eq!(started.as_ref(), Some(&session));
    Ok(())
}

#[test]
fn an_accepted_command_prompt_stays_sent_after_the_selection_moves() -> TestResult {
    let mut client = client()?;
    let session = client.create_session()?;
    let other = client.create_session()?;
    let delivery = Delivery::new(
        (session, client.selection_stamp()),
        "Review the change".into(),
        Some(commands::Completion::new("/review the change")),
        false,
        Vec::new(),
        (false, CommandId::TEST),
    );
    let mut submissions = Submissions::default();
    submissions.delivered(
        &client,
        Delivered {
            delivery,
            result: Ok(()),
        },
    );
    let (_, mut done) = submissions.command.take().ok_or("completion")?;
    assert!(!done.keep_for(Some(&other)));
    assert!(done.consume, "an accepted prompt became a kept draft");
    assert!(!done.notice.contains("draft kept"), "{}", done.notice);
    Ok(())
}

#[test]
fn a_prompt_staged_for_one_session_is_never_sent_to_another() -> TestResult {
    let mut client = client()?;
    let staged_for = client.create_session()?;
    let mut submissions = Submissions::default();
    submissions.submit(
        &mut client,
        "for the first session".into(),
        false,
        CommandId::TEST,
    );
    assert!(submissions.preparing());
    // A Session open settles while the prompt waits for the lane.
    assert_ne!(client.create_session()?, staged_for);
    submissions.send_ready(&mut client);
    assert!(client.peer_mut().prompts.is_empty());
    assert!(matches!(
        submissions.outcome.map(|(_, outcome)| outcome),
        Some((text, crate::backend::SubmissionSettlement::Refused(_), true))
            if text == "for the first session"
    ));
    Ok(())
}

/// A Session with its commands read, and nothing waiting.
fn ready_session() -> Result<Client<Peer>, Box<dyn std::error::Error>> {
    let mut client = client()?;
    client.peer_mut().release = true;
    client.create_session()?;
    client.enable_commands();
    client.refresh_commands();
    for _ in 0..4 {
        client.pump()?;
    }
    Ok(client)
}

/// A Session with MCP prompt content waiting on the operator connection.
fn mcp_waiting() -> Result<(Client<Peer>, Submissions), Box<dyn std::error::Error>> {
    let mut client = ready_session()?;
    client.peer_mut().release = false;
    let mut submissions = Submissions::default();
    submit_now(
        &mut submissions,
        &mut client,
        "/mcp__book__review".into(),
        false,
        CommandId::TEST,
    );
    if !client.mcp_content_pending() {
        return Err("the MCP content waits on the operator connection".into());
    }
    Ok((client, submissions))
}

/// The reply arrives late: no prompt is sent for it.
fn late_reply_starts_nothing(
    client: &mut Client<Peer>,
    submissions: &mut Submissions,
) -> TestResult {
    client.peer_mut().release = true;
    let prompts = client.peer_mut().prompts.len();
    for _ in 0..4 {
        client.pump()?;
        advance_now(submissions, client);
    }
    assert_eq!(client.peer_mut().prompts.len(), prompts);
    Ok(())
}

#[test]
fn a_late_mcp_reply_starts_no_prompt_after_a_quit() -> TestResult {
    let (mut client, mut submissions) = mcp_waiting()?;
    let (reply, _answer) = std::sync::mpsc::sync_channel(1);
    assert!(submissions
        .cancel_for(&mut client, &Command::Quit(reply))
        .is_some());
    assert!(!client.mcp_content_pending());
    late_reply_starts_nothing(&mut client, &mut submissions)
}

/// A reply that arrives after the Session changed starts no prompt in the
/// Session left: its content is discarded and the draft kept.
#[test]
fn a_late_mcp_reply_after_a_session_change_starts_no_prompt() -> TestResult {
    let (mut client, mut submissions) = mcp_waiting()?;
    client.peer_mut().release = true;
    client.create_session()?;
    late_reply_starts_nothing(&mut client, &mut submissions)?;
    let done = submissions
        .command
        .take()
        .map(|(_, done)| done)
        .ok_or("settled")?;
    assert!(
        !done.consume && done.notice.contains("discarded"),
        "{}",
        done.notice
    );
    Ok(())
}

/// Content staged as a prompt is refused at delivery once a queued command,
/// such as `/resume`, moved the selection.
#[test]
fn staged_mcp_content_is_kept_unsent_after_a_queued_resume_moves_the_session() -> TestResult {
    let (mut client, mut submissions) = mcp_waiting()?;
    client.peer_mut().release = true;
    let prompts = client.peer_mut().prompts.len();
    while submissions.advance(&mut client).is_none() {
        client.pump()?;
    }
    assert!(
        submissions.take_drafting(true).is_none(),
        "held for the queued command"
    );
    client.create_session()?;
    let draft = submissions.take_drafting(false).ok_or("staged")?;
    let crate::backend::step::Turn::Settle(drafted) = draft.begin(&mut client) else {
        return Err("a draft for a Session left settles unsent".into());
    };
    assert!(drafted.result.is_err());
    assert_eq!(client.peer_mut().prompts.len(), prompts);
    Ok(())
}

/// Send `/mcp pin` through the lane's Session step, waiting on the
/// operator connection.
fn pin_waiting(client: &mut Client<Peer>, submissions: &mut Submissions) -> TestResult {
    client.peer_mut().release = false;
    let dispatched = submit_now(
        submissions,
        client,
        "/mcp pin book docs://guide".into(),
        false,
        CommandId::TEST,
    );
    let planned = dispatched.planned.ok_or("a pin prepares its Session")?;
    let first = commands::mcp::begin(client, planned);
    let ready = crate::backend::step::run(client, first, |preparing, client, result| {
        preparing.advance(client, result)
    });
    submissions.operate(client, CommandId::TEST, ready);
    if !client.mcp_content_pending() {
        return Err("the pin waits on the operator connection".into());
    }
    Ok(())
}

/// A pin the service confirmed is reported, and its draft consumed, while
/// commands such as a picker wait queued; a pin whose wait a Session change
/// cut off is reported as possibly applied.
#[test]
fn a_confirmed_mcp_pin_is_kept_while_commands_wait() -> TestResult {
    let mut client = ready_session()?;
    let mut submissions = Submissions::default();
    let pinned_in = client.selected().cloned();
    pin_waiting(&mut client, &mut submissions)?;
    // Queued commands fence only a staged prompt, never the pin's receipt.
    assert!(submissions.take_drafting(true).is_none());
    client.peer_mut().release = true;
    for _ in 0..4 {
        client.pump()?;
        submissions.advance(&mut client);
    }
    let done = submissions
        .command
        .take()
        .map(|(_, done)| done)
        .ok_or("settled")?;
    assert!(done.consume, "{}", done.notice);
    assert_eq!(done.effect, commands::Effect::Applied);
    assert_eq!(done.session, pinned_in);
    pin_waiting(&mut client, &mut submissions)?;
    client.create_session()?;
    submissions.advance(&mut client);
    let done = submissions
        .command
        .take()
        .map(|(_, done)| done)
        .ok_or("settled")?;
    assert!(done.notice.contains("may have kept"), "{}", done.notice);
    assert!(matches!(done.view, Some(commands::View::NoticeText { .. })));
    Ok(())
}

/// MCP content staged as a prompt before a Session switch was queued is not
/// handed out while the switch waits; the switch then discards it.
#[test]
fn staged_mcp_content_waits_for_a_queued_switch_and_is_discarded_by_it() -> TestResult {
    let (mut client, mut submissions) = mcp_waiting()?;
    client.peer_mut().release = true;
    let prompts = client.peer_mut().prompts.len();
    let mut staged = false;
    for _ in 0..4 {
        client.pump()?;
        if submissions.advance(&mut client).is_some() {
            staged = true;
            break;
        }
    }
    assert!(
        staged && submissions.preparing(),
        "the reply staged a prompt"
    );
    assert!(
        submissions.take_drafting(true).is_none(),
        "held for the switch"
    );
    let id = client.selected().cloned().ok_or("a selected Session")?;
    let switch = Command::Select(crate::backend::Selection { id });
    submissions.cancel_for(&mut client, &switch);
    assert!(
        submissions.take_drafting(false).is_none(),
        "the switch discarded it"
    );
    assert_eq!(client.peer_mut().prompts.len(), prompts);
    Ok(())
}

/// Two Sessions; MCP content is staged as a prompt in the second, the
/// first is returned for `/resume`.
fn staged_beside_another(
) -> Result<(Client<Peer>, Submissions, SessionWireId), Box<dyn std::error::Error>> {
    let mut client = ready_session()?;
    let other = client.selected().cloned().ok_or("a selected Session")?;
    client.create_session()?;
    for _ in 0..4 {
        client.pump()?;
    }
    client.peer_mut().release = false;
    let mut submissions = Submissions::default();
    submit_now(
        &mut submissions,
        &mut client,
        "/mcp__book__review".into(),
        false,
        CommandId::TEST,
    );
    if !client.mcp_content_pending() {
        return Err("the MCP content waits on the operator connection".into());
    }
    client.peer_mut().release = true;
    for _ in 0..4 {
        client.pump()?;
        submissions.advance(&mut client);
    }
    if !submissions.preparing() {
        return Err("the reply staged a prompt".into());
    }
    Ok((client, submissions, other))
}

/// Submit `/resume` for `target` and run its Session change.
fn resume(
    client: &mut Client<Peer>,
    submissions: &mut Submissions,
    target: &SessionWireId,
) -> TestResult {
    let text = format!("/resume {}", target.as_inner().as_str());
    let dispatched = submissions.submit(client, text, false, CommandId::TEST);
    let planned = dispatched.planned.ok_or("the resume plans")?;
    let first = commands::session::begin(client, planned);
    let done = crate::backend::step::run(client, first, |changing, client, result| {
        changing.advance(client, result)
    });
    assert!(done.consume, "{}", done.notice);
    assert_eq!(client.selected(), Some(target));
    Ok(())
}

/// The staged draft settles unsent, and no prompt was sent.
fn staged_settles_unsent(
    client: &mut Client<Peer>,
    submissions: &mut Submissions,
    prompts: usize,
) -> TestResult {
    let draft = submissions.take_drafting(false).ok_or("staged")?;
    let crate::backend::step::Turn::Settle(drafted) = draft.begin(client) else {
        return Err("a draft for a selection left settles unsent".into());
    };
    assert!(drafted.result.is_err());
    assert_eq!(client.peer_mut().prompts.len(), prompts);
    Ok(())
}

/// A `/new` or `/resume` submitted while MCP content is staged as a prompt
/// plans and opens its target; the staged prompt is then kept unsent.
#[test]
fn a_resume_submitted_behind_staged_mcp_content_opens_its_target() -> TestResult {
    let (mut client, mut submissions, target) = staged_beside_another()?;
    let prompts = client.peer_mut().prompts.len();
    let new = submissions.submit(&mut client, "/new".into(), false, CommandId::TEST);
    assert!(
        new.planned.is_some(),
        "/new plans behind it: {}",
        new.notice
    );
    resume(&mut client, &mut submissions, &target)?;
    staged_settles_unsent(&mut client, &mut submissions, prompts)
}

/// Leaving the Session and returning to it still keeps the staged prompt
/// unsent: it belongs to the selection it was staged in.
#[test]
fn staged_mcp_content_is_kept_unsent_after_a_round_trip_back() -> TestResult {
    let (mut client, mut submissions, other) = staged_beside_another()?;
    let staged_in = client.selected().cloned().ok_or("a selected Session")?;
    let prompts = client.peer_mut().prompts.len();
    resume(&mut client, &mut submissions, &other)?;
    resume(&mut client, &mut submissions, &staged_in)?;
    staged_settles_unsent(&mut client, &mut submissions, prompts)
}

/// An ordinary prompt entered while MCP content is staged is settled
/// refused, its draft returned, so the send queue is not left waiting.
#[test]
fn a_prompt_entered_behind_staged_mcp_content_is_returned() -> TestResult {
    let (mut client, mut submissions, _) = staged_beside_another()?;
    let dispatched = submissions.submit(&mut client, "plain text".into(), false, CommandId::TEST);
    assert!(
        dispatched.notice.contains("MCP content"),
        "{}",
        dispatched.notice
    );
    let (_, (text, sent, human)) = submissions.outcome.take().ok_or("an outcome")?;
    assert_eq!(
        (text.as_str(), sent, human),
        (
            "plain text",
            crate::backend::SubmissionSettlement::Refused(None),
            true,
        )
    );
    Ok(())
}

/// An image entered behind staged MCP content, settled in the same tick as
/// the stale staged prompt's refusal, keeps its own rejection receipt.
#[test]
fn an_image_refusal_survives_the_stale_staged_prompt_settling_after_it() -> TestResult {
    let (mut client, mut submissions, other) = staged_beside_another()?;
    resume(&mut client, &mut submissions, &other)?;
    let file = serde_json::from_value(serde_json::json!({
        "uri":"data:image/png;base64,AA==", "name":"held.png"
    }))?;
    let image = CommandId(7);
    let prompt = crate::images::Prompt {
        text: "look at this".into(),
        files: vec![file],
    };
    submissions.submit_image(&mut client, prompt, image);
    let draft = submissions.take_drafting(false).ok_or("staged")?;
    let crate::backend::step::Turn::Settle(drafted) = draft.begin(&mut client) else {
        return Err("a draft for a selection left settles unsent".into());
    };
    submissions.drafted(&client, drafted);
    assert!(
        matches!(submissions.image_result, Some((id, Settlement::Rejected)) if id == image),
        "{:?}",
        submissions.image_result
    );
    assert!(matches!(submissions.outcome, Some((id, _)) if id == image));
    let (_, refused) = submissions
        .command
        .take()
        .ok_or("the staged prompt's refusal")?;
    assert!(!refused.consume, "{}", refused.notice);
    Ok(())
}
