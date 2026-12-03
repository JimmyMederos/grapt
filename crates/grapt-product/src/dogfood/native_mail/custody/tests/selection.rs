//! A selection whose gateway reply is lost is answered from the writer.
use super::*;
use crate::dogfood::native_mail::custody::target::TargetFailure;
use crate::dogfood::native_mail::tests::on_writer;
use driving::DriveState;
use grapt_store::gateway::GatewayError;

const RAW: &str = r#"{"project_id":"prj_fixture","agent_id":"agt_fixture"}"#;

#[derive(Debug)]
struct Fixed(grapt_types::IdToken);
impl IdAuthority for Fixed {
    fn mint(&self) -> grapt_types::IdToken {
        self.0.clone()
    }
}

/// Another Session in the fixture's store, holding a capability.
fn peer(context: &NativeMailContext, id: &str) -> Result<SessionId, Box<dyn std::error::Error>> {
    let ids = Fixed(grapt_types::IdToken::new(id).ok_or("id")?);
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_native_fixture").ok_or("project")?,
        "/fixture",
        "superseded native session",
    )?;
    let session = on_writer(context.test_gateway(), move |inbox| {
        let authorities = grapt_types::DeterministicAuthorities::new(&Clock, &ids);
        Ok(grapt_session::create_session(inbox.store_mut(), &authorities, &seed, &mut [])?.session)
    })?;
    context
        .custody
        .lock()
        .map_err(|_| "custody")?
        .put(session.clone(), "fixture-old-secret")?;
    Ok(session)
}

#[test]
fn a_lost_reply_revokes_only_what_nothing_reprovisioned() -> TestResult {
    let context = context(Some(RAW), true)?;
    let owners = owners(&context)?;
    let event: EventId = "evt_fixture_selected".parse()?;
    let revoked = peer(&context, "0000000000000003")?;
    let reprovisioned = peer(&context, "0000000000000004")?;
    let superseded = vec![revoked.clone(), reprovisioned.clone()];
    let unknown = GatewayError::ExclusivePanicked;
    assert!(matches!(
        owners.reconcile_selection(&unknown, &context.session, &event, superseded.clone()),
        Err(TargetFailure::Refused(_))
    ));
    let fingerprint = MailBindingExpectation::new(
        InstructionKey::new("stateengine-identity").ok_or("key")?,
        RAW.to_owned(),
    )?
    .fingerprint();
    {
        let (session, superseded, event) =
            (context.session.clone(), superseded.clone(), event.clone());
        let (revoked, reprovisioned) = (revoked.clone(), reprovisioned.clone());
        on_writer(context.test_gateway(), move |inbox| {
            inbox.select_native_mail_target(&session, &superseded, &fingerprint, &event, 1)?;
            // A later revision must not make the committed transition look refused.
            inbox.revoke_native_mail_target(&session, &"evt_fixture_later".parse()?, 2)?;
            // A reprovision after the commit appends its own state first.
            inbox.revoke_native_mail_target(
                &reprovisioned,
                &"evt_fixture_reprovision".parse()?,
                3,
            )?;
            // A stop keeps the revoked generation it holds.
            inbox.hold_native_mail_wakes(&revoked, 4)?;
            Ok(())
        })?;
    }
    assert!(matches!(
        owners.reconcile_selection(&unknown, &context.session, &event, superseded),
        Ok(Ok(true))
    ));
    let custody = context.custody.lock().map_err(|_| "custody")?;
    assert!(
        custody.values.contains_key(&reprovisioned),
        "a reprovisioned capability was dropped"
    );
    assert!(
        !custody.values.contains_key(&revoked),
        "a revoked capability survived"
    );
    Ok(())
}

#[tokio::test]
async fn an_unconfirmed_owner_never_opens_its_transport() -> TestResult {
    let fixture = context(Some(RAW), true)?;
    let owners = owners(&fixture)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut mail = context(Some(RAW), true)?;
    mail.use_test_port(NonZeroU16::new(listener.local_addr()?.port()).ok_or("port")?);
    let session = mail.session.clone();
    let owner = Owner::new(mail, Arc::new(Notify::new()));
    owner.selection_unconfirmed.store(true, Ordering::SeqCst);
    assert!(matches!(
        owners.drive_one(session, owner).await,
        DriveState::Idle
    ));
    let connected =
        tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept()).await;
    assert!(
        connected.is_err(),
        "an unconfirmed owner opened its transport"
    );
    Ok(())
}

#[tokio::test]
async fn an_unconfirmed_owner_still_closes_when_retired_under_a_busy_lease() -> TestResult {
    let fixture = context(Some(RAW), true)?;
    let owners = owners(&fixture)?;
    let mut mail = context(Some(RAW), true)?;
    let binding = mail
        .current_binding()
        .map_err(|e| e.to_string())?
        .ok_or("binding")?;
    mail.runtime = Some(grapt_runtime::mailbox::remote::http::http_mailbox(
        NonZeroU16::new(1).ok_or("port")?,
        binding.capability.clone(),
        mail.gateway.clone(),
        binding.scope.clone(),
        MailTransportClientInstanceId::try_new("native-fixture")?,
    )?);
    let session = mail.session.clone();
    let owner = Owner::new(mail, Arc::new(Notify::new()));
    owner.selection_unconfirmed.store(true, Ordering::SeqCst);
    let lease = owner.context.clone().lock_owned().await;
    owners.retire_owner(&owner);
    drop(lease);
    owners.drive_one(session, owner.clone()).await;
    assert!(
        owner.context.lock().await.close_pending,
        "a retired transport was never asked to close"
    );
    Ok(())
}
