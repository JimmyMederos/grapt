use super::*;
use crate::backend::setup::{attach_now, leave_directory, plan, retry, roster};
use crate::launch::Readiness;
use grapt_client::{
    Bounds, CatalogOperation, ContractDouble, FramePoll, Operation, SessionOperation, Transport,
    TransportError, WireRequest, WireResponse,
};
#[derive(Debug)]
struct Peer {
    inner: ContractDouble,
    pending: bool,
    fail: bool,
    writes: usize,
}
impl Transport for Peer {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        if matches!(
            request.operation(),
            Operation::Session(SessionOperation::Create)
                | Operation::Session(SessionOperation::Prompt)
        ) {
            self.writes += 1;
        }
        self.inner.call(request)
    }
}
impl Connection for Peer {
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        self.inner.poll_frame()
    }
    fn subscribed(&self) -> bool {
        self.inner.subscribed()
    }
    fn resubscribe(&mut self) {
        self.inner.resubscribe();
    }
    fn begin_read(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        if request.operation() != Operation::Catalog(CatalogOperation::ProjectCurrent) {
            return self.call(request).map(Some);
        }
        self.pending = true;
        Ok(None)
    }
    fn cancel_read(&mut self) {
        self.pending = false;
    }
    fn poll_read(&mut self) -> Result<Option<WireResponse>, TransportError> {
        if self.pending {
            self.pending = false;
            return Ok(None);
        }
        if self.fail {
            return Ok(Some(WireResponse {
                status: 400,
                body: grapt_client::wire::encode_invalid_request("dubious ownership").map_err(
                    |error| TransportError::Io {
                        reason: error.to_string(),
                    },
                )?,
            }));
        }
        self.inner
            .call(
                &WireRequest::new(
                    Operation::Catalog(CatalogOperation::ProjectCurrent),
                    None,
                    None,
                )?
                .with_query("location[directory]", "/work/project-a"),
            )
            .map(Some)
    }
}
#[test]
fn failed_directory_keeps_unknown_binding_and_retry_restores_the_live_roster(
) -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("r-directory-{}", std::process::id()));
    std::fs::create_dir(&path)?;
    let checked = (|| -> Result<(), Box<dyn std::error::Error>> {
        let mut client = Client::new(
            Peer {
                inner: ContractDouble::new(),
                pending: false,
                fail: true,
                writes: 0,
            },
            Bounds::PRODUCTION,
        );
        client.set_catalog_profile(&path);
        let mut directory = Directory::new("/work/project-a".into());
        assert!(directory.advance(&mut client).is_none());
        assert!(directory.advance(&mut client).is_none());
        assert!(client.project().is_none());
        assert!(roster(&client).is_none());
        assert_eq!(directory.advance(&mut client), Some(Advance::Unresolved));
        assert!(directory
            .notice()
            .is_some_and(|note| note.contains("dubious ownership")));
        assert!(directory.wait().is_none());
        for _ in 0..4 {
            assert!(directory.advance(&mut client).is_none());
        }
        assert!(client.project().is_none());
        assert!(client.create_session().is_err());
        let mut retained = Some(directory);
        let plan = plan(None, None);
        assert!(retry(&mut retained, Readiness::Unresolved, plan).is_none());
        directory = retained.ok_or("retry lost the directory")?;
        client.peer_mut().fail = false;
        assert!(directory.advance(&mut client).is_none());
        assert!(directory.advance(&mut client).is_none());
        assert_eq!(directory.advance(&mut client), Some(Advance::Attach));
        assert_eq!(attach_now(&mut client, None)?, Readiness::Loading);
        assert!(roster(&client).is_none());
        assert!(client.recovery_wait().is_some());
        for _ in 0..3 {
            client.pump()?;
        }
        assert!(!client.agents().is_empty());
        assert!(client.agent().is_some());
        assert!(client.model().is_some());
        assert_eq!(crate::launch::readiness(&client), Readiness::Ready);
        assert_eq!(client.peer_mut().writes, 0);
        Ok(())
    })();
    std::fs::remove_dir_all(path)?;
    checked
}

#[test]
fn selecting_a_session_cancels_both_delayed_directory_success_and_refusal(
) -> Result<(), Box<dyn std::error::Error>> {
    for fail in [false, true] {
        let inner = ContractDouble::new();
        let mut client = Client::new(
            Peer {
                inner,
                pending: false,
                fail,
                writes: 0,
            },
            Bounds::PRODUCTION,
        );
        client.offer_directory("/work/project-a")?;
        client.begin_directory_draft()?;
        let agent = client.agents().first().ok_or("agent")?.id.clone();
        let model = client.models().first().ok_or("model")?.clone();
        client.select_agent(&agent)?;
        client.select_model(&model)?;
        let session = client.create_session()?;
        client.peer_mut().writes = 0;
        let mut directory = Some(Directory::new("/work/old-directory".into()));
        assert!(directory
            .as_mut()
            .ok_or("directory")?
            .advance(&mut client)
            .is_none());
        assert!(client.peer_mut().pending);
        leave_directory(&mut client, &mut directory);
        client.resume_session(&session)?;
        assert!(directory.is_none());
        assert!(!client.peer_mut().pending);
        let project = client.project().cloned();
        for _ in 0..4 {
            assert!(directory
                .as_mut()
                .and_then(|directory| directory.advance(&mut client))
                .is_none());
            client.pump()?;
        }
        assert_eq!(client.selected(), Some(&session));
        assert_eq!(client.project(), project.as_ref());
        assert_eq!(client.peer_mut().writes, 0);
    }
    Ok(())
}

#[test]
fn a_draft_created_over_a_live_catalog_keeps_its_choices_without_a_cache(
) -> Result<(), Box<dyn std::error::Error>> {
    // A file where the profile directory should be, inside a directory
    // made for this test: no cache can be read or written under it.
    let private = crate::test_support::Profile::new()?;
    let path = private.0.join("profile");
    std::fs::write(&path, b"not a directory")?;
    let mut client = Client::new(
        Peer {
            inner: ContractDouble::new(),
            pending: false,
            fail: false,
            writes: 0,
        },
        Bounds::PRODUCTION,
    );
    client.set_catalog_profile(&path);
    let mut directory = Directory::new("/work/project-a".into());
    while directory.advance(&mut client).is_none() {}
    attach_now(&mut client, None)?;
    for _ in 0..3 {
        client.pump()?;
    }
    let agent = client.agents().first().ok_or("live agent")?.id.clone();
    let model = client.models().first().ok_or("live model")?.clone();
    client.select_agent(&agent)?;
    client.select_model(&model)?;
    assert!(client.ready_to_chat());
    let mut submissions = crate::backend::first_prompt::Submissions::default();
    let id = crate::backend::CommandId::TEST;
    submissions.submit(&mut client, "first task".into(), false, id);
    submissions.send_ready(&mut client);
    assert!(client.selected().is_some());
    assert!(client.ready_to_chat(), "the draft's choices were dropped");
    assert_eq!(client.peer_mut().writes, 2, "create, then the prompt");
    assert!(matches!(
        submissions.outcome,
        Some((
            _,
            (_, crate::backend::SubmissionSettlement::Accepted(_), true)
        ))
    ));
    Ok(())
}
