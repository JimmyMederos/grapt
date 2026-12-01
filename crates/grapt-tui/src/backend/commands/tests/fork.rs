use super::*;

#[derive(Debug)]
struct ForkPeer {
    inner: ContractDouble,
    requests: Vec<serde_json::Value>,
    fail: bool,
    prompts: usize,
}
impl Transport for ForkPeer {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        if request.operation() == Operation::SessionPrompt {
            self.prompts += 1;
        }
        if request.operation() == Operation::SessionRewindPreview {
            let session = request
                .path()
                .split('/')
                .nth(3)
                .ok_or(TransportError::NotConnected)?;
            return Ok(WireResponse { status:200, body:serde_json::json!({"data":{
                "sessionID":session,"messageID":"msg_selected","tip":12,"prompt":"edit this earlier task"
            }}).to_string().into_bytes() });
        }
        if request.operation() == Operation::SessionFork {
            self.requests.push(
                serde_json::from_slice(request.body().ok_or(TransportError::NotConnected)?)
                    .map_err(|_| TransportError::NotConnected)?,
            );
            if self.fail {
                return Ok(WireResponse {
                    status: 503,
                    body: Vec::new(),
                });
            }
            let parent = grapt_client::wire::SessionWireId::parse(
                request
                    .path()
                    .split('/')
                    .nth(3)
                    .ok_or(TransportError::NotConnected)?
                    .to_owned(),
            )
            .ok_or(TransportError::NotConnected)?;
            let child = self
                .inner
                .create_child_session("Fork", &parent)
                .ok_or(TransportError::NotConnected)?;
            return self.inner.call(
                &WireRequest::new(Operation::SessionGet, Some(&child), None)
                    .map_err(|_| TransportError::NotConnected)?,
            );
        }
        self.inner.call(request)
    }
}
impl Connection for ForkPeer {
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

/// Run `/fork` to its end as the command lane would.
fn staged(client: &mut Client<ForkPeer>, text: &str) -> TestResult<Completion> {
    let done = execute(client, text).ok_or("command")?;
    Ok(crate::backend::first_prompt::Submissions::send_staged(client, done).ok_or("settled")?)
}

fn fork_client() -> TestResult<Client<ForkPeer>> {
    let mut client = Client::new(
        ForkPeer {
            inner: ContractDouble::new(),
            requests: Vec::new(),
            fail: false,
            prompts: 0,
        },
        Bounds::PRODUCTION,
    );
    client.refresh_projects()?;
    let project = client.projects().first().cloned().ok_or("project")?;
    client.select_project(&project)?;
    let agent = client.agents().first().ok_or("agent")?.id.clone();
    client.select_agent(&agent)?;
    let model = client
        .models()
        .iter()
        .find(|m| m.enabled)
        .cloned()
        .ok_or("model")?;
    client.select_model(&model)?;
    client.create_session()?;
    Ok(client)
}

#[test]
fn fork_opens_a_child_stages_an_earlier_prompt_and_never_replays_a_refusal() -> TestResult {
    let mut client = fork_client()?;
    let parent = client.selected().cloned().ok_or("parent")?;
    let latest = staged(&mut client, "/fork")?;
    assert!(latest.consume && latest.replacement.is_none());
    assert_ne!(client.selected(), Some(&parent));
    assert_eq!(client.peer_mut().requests[0], serde_json::json!({}));
    let earlier = staged(&mut client, "/fork 2")?;
    assert!(earlier.consume);
    assert_eq!(
        earlier.replacement.as_deref(),
        Some("edit this earlier task")
    );
    assert_eq!(
        client.peer_mut().requests[1],
        serde_json::json!({"beforeMessageID":"msg_selected"})
    );
    let selected = client.selected().cloned();
    client.peer_mut().fail = true;
    let failed = staged(&mut client, "/fork")?;
    assert!(!failed.consume && failed.replacement.is_none());
    assert_eq!(client.selected(), selected.as_ref());
    assert_eq!(client.peer_mut().requests.len(), 3);
    for command in ["/fork 0", "/fork 201", "/fork invalid"] {
        assert!(!staged(&mut client, command)?.consume);
    }
    assert_eq!(client.peer_mut().requests.len(), 3);
    assert_eq!(client.peer_mut().prompts, 0);
    Ok(())
}

/// A fork confirmed after leaving the parent and coming back never opens its
/// child over that newer selection: the child is named, unopened.
#[test]
fn a_fork_confirmed_after_a_round_trip_names_its_child_unopened() -> TestResult {
    let mut client = fork_client()?;
    let parent = client.selected().cloned().ok_or("parent")?;
    let away = client.create_session()?;
    client.select(&parent)?;
    let done = execute(&mut client, "/fork").ok_or("command")?;
    let crate::backend::step::Turn::Step(changing, Ok(grapt_client::Accepted::Next(fork))) =
        crate::backend::commands::session::begin(&mut client, done)
    else {
        return Err("the fork starts with its request".into());
    };
    let receipt = client.peer_mut().call(&fork.request);
    let Ok(grapt_client::Accepted::Done(forked)) = client.accept(fork, receipt) else {
        return Err("the fork is confirmed".into());
    };
    client.select(&away)?;
    client.select(&parent)?;
    let next = changing.advance(&mut client, Ok(forked));
    let settled = crate::backend::step::run(&mut client, next, |c, client, r| c.advance(client, r));
    assert!(settled.consume && settled.replacement.is_none());
    assert!(
        settled.notice.contains("reopen it from Sessions"),
        "{}",
        settled.notice
    );
    assert_eq!(client.selected(), Some(&parent));
    Ok(())
}

/// An entered fork overtaken by a waiting picker ticket still consumes its
/// draft and names its child.
#[test]
fn an_entered_fork_reaches_a_ui_waiting_on_another_session_named() -> TestResult {
    let mut client = fork_client()?;
    let forked = staged(&mut client, "/fork")?;
    let child = client.selected().ok_or("child")?;
    let id = grapt_client::wire::Spelled::spelled(child);
    let mut ui = crate::ui::Ui::new(false);
    ui.composer.insert_str("/fork");
    ui.pending = Some("/fork".into());
    let settled = crate::backend::Settled {
        id: crate::backend::CommandId::TEST,
        outcome: crate::backend::Outcome::Command(Box::new(forked)),
    };
    crate::deliver(&mut ui, vec![settled], false);
    assert_eq!(ui.composer.lines(), &[""]);
    assert!(ui.publish_command_result(None));
    assert!(
        ui.command_notice
            .as_deref()
            .is_some_and(|notice| notice.contains(id)),
        "{:?}",
        ui.command_notice
    );
    Ok(())
}
