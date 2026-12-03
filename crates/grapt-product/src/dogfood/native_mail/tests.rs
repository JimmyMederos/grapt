use super::*;
use grapt_mail_transport::identity::ExclusiveSourceCursor;
use grapt_types::IdToken;
pub(in crate::dogfood::native_mail) mod http;
mod origin;
mod retry_floor;
#[derive(Debug)]
struct Ids;
impl IdAuthority for Ids {
    fn mint(&self) -> IdToken {
        IdToken::new("0000000000000001").unwrap_or_else(|| panic!("id"))
    }
}
type TestResult = Result<(), Box<dyn std::error::Error>>;
/// The error a writer closure answers with: it crosses to the writer thread.
pub(in crate::dogfood::native_mail) type WriterError = Box<dyn std::error::Error + Send + Sync>;
/// Run `work` on the fixture gateway's writer and wait for it.
pub(in crate::dogfood::native_mail) fn on_writer<R: Send + 'static>(
    gateway: &InboxGateway,
    work: impl FnOnce(&mut LentInbox<'_>) -> Result<R, WriterError> + Send + 'static,
) -> Result<R, Box<dyn std::error::Error>> {
    let gateway = gateway.clone();
    let answer =
        crate::dogfood::read_projection::blocking(move || gateway.exclusive_blocking(work))
            .map_err(|error| error.to_string())?;
    answer.map_err(|error| {
        let error: Box<dyn std::error::Error> = error;
        error
    })
}
pub(in crate::dogfood::native_mail) fn context(
    binding: Option<&str>,
    capability: bool,
) -> Result<NativeMailContext, Box<dyn std::error::Error>> {
    context_at(binding, capability, "/fixture")
}
pub(in crate::dogfood::native_mail) fn context_at(
    binding: Option<&str>,
    capability: bool,
    directory: &str,
) -> Result<NativeMailContext, Box<dyn std::error::Error>> {
    let mut store = grapt_store::EventStore::open_in_memory()?;
    let clock = super::custody::tests::Clock;
    let authorities = grapt_types::DeterministicAuthorities::new(&clock, &Ids);
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_native_fixture").ok_or("project")?,
        directory,
        "native binding",
    )?;
    let session = grapt_session::create_session(&mut store, &authorities, &seed, &mut [])?.session;
    InstructionService::ensure_tables(&mut store)?;
    if let Some(raw) = binding {
        InstructionService::put_entry(
            &mut store,
            &session,
            &InstructionKey::new("stateengine-identity").ok_or("key")?,
            raw,
            1,
        )?;
    }
    // The context's handle keeps the writer serving after the owner drops.
    let gateway = crate::dogfood::test_gateway::TestGateway::start(store)?.gateway();
    let custody = Arc::new(Mutex::new(SessionCapabilities::default()));
    if capability {
        custody
            .lock()
            .map_err(|_| "custody")?
            .put(session.clone(), "fixture-secret")?;
    }
    Ok(NativeMailContext::new(
        session,
        gateway,
        custody,
        Arc::new(Ids),
        Arc::new(super::custody::tests::Clock),
    )
    .map_err(|e| e.to_string())?)
}
#[tokio::test]
async fn a_refused_preparation_never_cancels_a_queued_close() -> TestResult {
    let mut context = context(None, false)?;
    let mut recovery = recovery::Recovery::default();
    context.close_pending = true;
    context.escalate_refusal(&mut recovery, recovery::Action::Local);
    assert!(
        context.close_pending,
        "a local refusal dropped the queued close"
    );
    context.close_pending = false;
    context.escalate_refusal(&mut recovery, recovery::Action::Local);
    assert!(
        !context.close_pending,
        "a local refusal queued a peer close"
    );
    Ok(())
}
#[test]
fn a_refused_unlocked_scan_keeps_a_rebind_raised_meanwhile() -> TestResult {
    let raw = r#"{"project_id":"secode","agent_id":"coder"}"#;
    let mut context = context(Some(raw), true)?;
    // The peer revoked the credential while the scan read without the context:
    // the service parks the revision it observed.
    let revision = Arc::new(());
    context.require_rebind();
    context.blocked_revision = Some(Arc::clone(&revision));
    context.verified_revision = Some(Arc::clone(&revision));
    context.attention = MailAttentionInfo::RebindRequired;
    let refused = ObservedRead {
        read: Err(RemoteMailboxError::StoreUnavailable),
        expected: MailBindingExpectation::new(
            InstructionKey::new("stateengine-identity").ok_or("key")?,
            raw.into(),
        )?,
    };
    context
        .finish_observed(refused, false)
        .map_err(|error| format!("a fenced refusal became a transport failure: {error:?}"))?;
    assert!(context
        .blocked_revision
        .as_ref()
        .is_some_and(|blocked| Arc::ptr_eq(blocked, &revision)));
    assert!(context
        .verified_revision
        .as_ref()
        .is_some_and(|verified| Arc::ptr_eq(verified, &revision)));
    assert_eq!(context.attention, MailAttentionInfo::RebindRequired);
    assert_eq!(
        context.recovery_action, None,
        "a local retry replaced the rebind"
    );
    assert!(context.batch.is_none() && context.pending);
    Ok(())
}
#[tokio::test]
async fn absent_and_incognito_identity_disable_mail_without_open_or_consumption() -> TestResult {
    for binding in [None, Some(r#"{"scope":"incognito"}"#)] {
        let mut context = context(binding, false)?;
        context
            .refresh(StepNumber::new(1).ok_or("step")?)
            .await
            .map_err(|e| e.to_string())?;
        assert!(context.take_batch().map_err(|e| e.to_string())?.is_none());
        assert!(!context.pending);
        assert!(context.runtime.is_none());
        context.finish().await?;
    }
    Ok(())
}
#[test]
fn invalid_or_uncustodied_binding_is_a_refusal_and_replacement_revokes_prepared_batch() -> TestResult
{
    let bound = r#"{"project_id":"secode","agent_id":"coder"}"#;
    let missing = context(Some(bound), false)?;
    assert!(matches!(missing.current_binding(), Err(E::Capability)));
    let invalid = context(Some(r#"{"project_id":"secode"}"#), true)?;
    assert!(matches!(invalid.current_binding(), Err(E::Binding)));
    let mut context = context(Some(bound), true)?;
    context.binding = context.current_binding().map_err(|e| e.to_string())?;
    context.prepared = true;
    context
        .custody
        .lock()
        .map_err(|_| "custody")?
        .put(context.session.clone(), "fixture-secret")?;
    assert!(
        matches!(context.take_batch(), Err(E::Rebound)),
        "replacement with identical bytes must revoke old custody"
    );
    assert!(matches!(context.take_batch(), Err(E::Incomplete)));
    Ok(())
}
#[test]
fn durable_binding_change_cannot_reuse_old_native_mail_scope() -> TestResult {
    let mut context = context(Some(r#"{"project_id":"secode","agent_id":"coder"}"#), true)?;
    context.binding = context.current_binding().map_err(|e| e.to_string())?;
    context.prepared = true;
    let session = context.session.clone();
    on_writer(context.test_gateway(), move |inbox| {
        InstructionService::put_entry(
            inbox.store_mut(),
            &session,
            &InstructionKey::new("stateengine-identity").ok_or("key")?,
            r#"{"project_id":"secode","agent_id":"foreign"}"#,
            2,
        )?;
        Ok(())
    })?;
    assert!(matches!(context.take_batch(), Err(E::Rebound)));
    Ok(())
}

#[test]
fn changing_only_binding_metadata_revokes_the_prepared_batch() -> TestResult {
    let mut context = context(Some(r#"{"project_id":"secode","agent_id":"coder"}"#), true)?;
    context.binding = context.current_binding().map_err(|e| e.to_string())?;
    context.prepared = true;
    let session = context.session.clone();
    on_writer(context.test_gateway(), move |inbox| {
        InstructionService::put_entry(
            inbox.store_mut(),
            &session,
            &InstructionKey::new("stateengine-identity").ok_or("key")?,
            r#"{"project_id":"secode","agent_id":"coder","scope":"project"}"#,
            2,
        )?;
        Ok(())
    })?;
    assert!(matches!(context.take_batch(), Err(E::Rebound)));
    Ok(())
}

#[test]
fn unreadable_instruction_owner_is_not_an_absent_binding() -> TestResult {
    let context = context(None, false)?;
    on_writer(context.test_gateway(), |inbox| {
        inbox
            .store()
            .connection()
            .execute("DROP TABLE instruction_entry", [])?;
        Ok(())
    })?;
    assert!(matches!(context.current_binding(), Err(E::Binding)));
    Ok(())
}

#[test]
fn nmv2_native_protocol_is_explicit_and_unknown_protocol_refuses() -> TestResult {
    for (raw, expected) in [
        (
            r#"{"project_id":"secode","agent_id":"coder"}"#,
            progress::MailTransportVersion::V1,
        ),
        (
            r#"{"project_id":"secode","agent_id":"coder","mail_transport_protocol":"remote-seat-mail-transport/v2"}"#,
            progress::MailTransportVersion::V2,
        ),
    ] {
        assert_eq!(
            context(Some(raw), true)?
                .current_binding()
                .map_err(|e| e.to_string())?
                .ok_or("binding")?
                .protocol,
            expected
        );
    }
    let invalid = context(
        Some(r#"{"project_id":"secode","agent_id":"coder","mail_transport_protocol":"future"}"#),
        true,
    )?;
    assert!(matches!(invalid.current_binding(), Err(E::Binding)));
    Ok(())
}
