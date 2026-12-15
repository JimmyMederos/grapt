use super::*;
use grapt_api::wire::{HostControlApplicationPort, InstructionEntryKeyDto, WireId};
use grapt_service::RegistrationRecord;
use grapt_types::service::{
    Endpoint, EnvironmentReceipt, OwnerReceipt, ProcessId, ServiceGeneration, ServiceInstanceId,
    ServiceRegistrationVersion, ServiceSlotId,
};
use grapt_types::ClockAuthority;
use std::time::Duration;

#[tokio::test]
async fn keyed_host_acceptance_is_readable_while_every_wal_reader_is_held(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let store = grapt_store::EventStore::open(&root.path().join("host.sqlite3"), "host-fixture")?;
    let pool = store.read_pool()?.ok_or("reader pool")?;
    let (app, mut driver) = crate::application::test_provider::open_in_mode(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
        crate::assembly::Mode::Persistent {
            external_host: true,
        },
    )?;
    let principal = register_host(root.path(), &app)?;
    let session = app.create_session_record(&grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace path")?.to_owned(),
        "host readback fixture",
    )?)?;
    let input: MessageId = "msg_host_readback".parse()?;
    crate::continuation::promote_test_input(
        &app.inbox_gateway(),
        &session,
        &input,
        "original input",
    )?;
    let (admitted, owner) = (input.clone(), session.clone());
    let expected = app
        .inbox_gateway()
        .exclusive(move |inbox| inbox.admission_coordinates_in(&owner, &admitted))
        .await??
        .seq;
    let session_id = WireId::parse(session.as_str().to_owned()).ok_or("session")?;
    let binding = bind(&app, &principal, &session)?;
    let held = crate::application::test_readers::HeldReaders::new(pool)?;
    let response = app
        .host_control(
            principal.clone(),
            HostControlRequest::Input {
                session: session_id.clone(),
                input: WireId::parse(input.as_str().to_owned()).ok_or("input")?,
            },
        )
        .await
        .map_err(|error| format!("host readback failed: {error:?}"))?;
    let data = &serde_json::to_value(response)?["data"];
    assert_eq!(data["id"], input.as_str());
    assert_eq!(data["admittedSeq"], expected);

    let (stop, stopped) = tokio::sync::oneshot::channel();
    let drive = tokio::spawn(async move {
        driver
            .run_until(async {
                let _ = stopped.await;
            })
            .await
    });
    let service = &binding["service"];
    let notice = decode(json!({
        "id":"msg_host_notice", "targetID":binding["targetID"], "binding":binding["binding"],
        "messages":["msg-fixture-native"], "incarnation":service["incarnation"],
        "serviceInstance":service["serviceInstance"], "generation":service["generation"],
        "registrationVersion":service["registrationVersion"],
    }))?;
    let offered = tokio::time::timeout(
        Duration::from_secs(3),
        app.host_control(
            principal,
            HostControlRequest::Notice {
                session: session_id,
                request: notice,
            },
        ),
    )
    .await;
    drop(held);
    stop.send(()).map_err(|()| "notice driver stopped early")?;
    drive.await??;
    let offered = offered?.map_err(|error| format!("notice admission failed: {error:?}"))?;
    let offered = serde_json::to_value(offered)?;
    assert_eq!(offered["data"]["id"], "msg_host_notice");
    assert_eq!(offered["data"]["kind"], "synthetic");
    Ok(())
}

/// A principal the fixture service authenticated, as a host request has.
pub(crate) fn register_host(
    root: &Path,
    app: &ServerApplication,
) -> Result<SealedPrincipal, Box<dyn std::error::Error>> {
    let pid = ProcessId::new(std::process::id()).ok_or("process")?;
    let owner = OwnerReceipt::new(
        ServiceSlotId::new("product").ok_or("slot")?,
        ServiceInstanceId::new("fixture").ok_or("instance")?,
        EnvironmentReceipt::new("test").ok_or("environment")?,
        ServiceGeneration::new(1),
        pid,
        Endpoint::new("http://127.0.0.1:1").ok_or("endpoint")?,
    );
    let registration = RegistrationRecord::new(
        owner,
        ServiceRegistrationVersion::new("0.1.0").ok_or("version")?,
        app.clock.now(),
    )?;
    std::fs::write(root.join("registration"), registration.encode())?;
    let service = crate::compose_host::product_service(
        &crate::compose_host::host_limits()?,
        &crate::input::Credential {
            username: "fixture".into(),
            secret: "secret".into(),
        },
        pid,
        &crate::input::read_config(&root.join("service.conf"), "fixture")?,
        None,
    )?;
    service
        .authenticate_credential(&grapt_api::PresentedCredential::new(
            "Basic Zml4dHVyZTpzZWNyZXQ=",
        ))
        .map_err(|error| format!("fixture authentication failed: {error:?}").into())
}

fn bind(
    app: &ServerApplication,
    principal: &SealedPrincipal,
    session: &SessionId,
) -> Result<serde_json::Value, String> {
    use crate::application::context;
    context::put(
        app, session.clone(), InstructionEntryKeyDto::parse("stateengine-identity".into()).ok_or("identity key")?,
        decode(json!({"value":{"scope":"project","project_id":"fixture-project","agent_id":"fixture-seat"}})).map_err(|e| e.to_string())?,
    )
    .map_err(|error| format!("identity refused: {error:?}"))?;
    context::capability(
        app,
        principal.clone(),
        session.clone(),
        decode(json!({"capability":"synthetic-fixture-capability"})).map_err(|e| e.to_string())?,
    )
    .map_err(|error| format!("capability refused: {error:?}"))?;
    serde_json::to_value(
        app.host_notice_binding(session)
            .map_err(|error| format!("{error:?}"))?,
    )
    .map_err(|error| error.to_string())
}
