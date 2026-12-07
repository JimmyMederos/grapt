use super::{AggregateId, EventStore, FormProjector, FormService, GlobalFormBinding};
use crate::form::{catalog::FormState, global_catalog::global_form};
use grapt_types::{FormId, LocationRef, McpElicitationId};
use serde_json::json;

#[test]
fn global_binding_byte_bound_is_a_validation_refusal() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("events.db");
    let mut store = EventStore::open(&path, "test")?;
    FormService::initialize(&mut store)?;
    let raw = rusqlite::Connection::open(&path)?;
    let id: FormId = "frm_bound".parse()?;
    raw.execute(
        "INSERT INTO form_request (id, title, status, global_binding) VALUES (?1, 'Test', 'pending', ?2)",
        (id.as_str(), format!("{}x", "é".repeat(4096))),
    )?;
    let error = global_form(&store, &id)
        .err()
        .ok_or("oversized binding was accepted")?;
    assert!(matches!(error, crate::form::FormError::GlobalBindingBound));
    assert!(!error.is_storage_failure());
    assert_eq!(error.to_string(), "sqlite: Invalid column type Null at index: 2, name: CASE WHEN octet_length(global_binding) <= 8192 THEN global_binding END");
    Ok(())
}

#[test]
fn replay_rebuilds_global_state_from_the_same_canonical_form_facts(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut store = EventStore::open_in_memory()?;
    FormService::initialize(&mut store)?;
    let id: FormId = "frm_global".parse()?;
    let owner = GlobalFormBinding {
        elicitation: McpElicitationId::new("elicitation-one").ok_or("id")?,
        connection: McpElicitationId::new("process-one-connection-one").ok_or("connection")?,
        location: LocationRef::new("/global-form-test", None)?,
        call: None,
    };
    let aggregate = AggregateId::Form(id.clone());
    store.elect_writer(&aggregate)?;
    let info = json!({"id":id.as_str(),"sessionID":"global","title":"Name","fields":[{"key":"name","type":"string","required":true}]});
    let binding = json!({"elicitation":owner.elicitation.as_str(),"directory":owner.location.directory(),"connection":owner.connection.as_str()});
    for (index, (kind, mut data)) in [
        ("form.created", json!({"form":info})),
        ("form.suspended", json!({"reason":"process-loss"})),
        ("form.replied", json!({"answer":{"name":"Ada"}})),
    ]
    .into_iter()
    .enumerate()
    {
        data["formID"] = json!(id.as_str());
        data["owner"] = binding.clone();
        let event = format!("evt_replay_{index}").parse()?;
        let (_, notices) = store.append(
            crate::AppendInput {
                id: &event,
                writer: store.fencing_token(&aggregate)?,
                aggregate: aggregate.clone(),
                kind_name: kind,
                version: grapt_types::EventVersion::new(2).ok_or("version")?,
                created_ms: 1,
                data: &data,
            },
            &mut [],
        )?;
        notices.discard();
    }
    assert!(
        global_form(&store, &id).is_err(),
        "missing projection cannot be reported as an absent form"
    );
    let caught = store.catch_up(&aggregate, &mut FormProjector)?;
    assert_eq!(caught.projected, 3);
    caught.notices.discard();
    let after = global_form(&store, &id)?.ok_or("form")?;
    assert_eq!(after.binding, owner);
    assert_eq!(after.info, info);
    assert_eq!(after.state, FormState::Answered(json!({"name":"Ada"})));
    Ok(())
}
