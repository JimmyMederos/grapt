use grapt_store::event::{mail_progress::*, EventKind};
use grapt_store::{AggregateId, AppendInput, DecodeError, EventStore, WriteError};
use grapt_types::{
    remote_mail::{progress::*, *},
    SeatRecipientId,
};
use serde_json::json;
type TestResult = Result<(), Box<dyn std::error::Error>>;
fn fact() -> Result<MailPageRecorded, Box<dyn std::error::Error>> {
    let stream = MailStream {
        projects: ProjectPair::new(
            SourceProjectId::try_new("source")?,
            TargetProjectId::try_new("secode")?,
        ),
        principal: SourcePrincipalId::try_new("coder")?,
        recipient: SeatRecipientId::try_new("coder")?,
        protocol: MailTransportVersion::V2,
    };
    let gap = RefusedMailRow::new(
        None,
        0,
        8,
        RefusedRowReason::MalformedEnvelope,
        ExclusiveSourceCursor::try_new("ref1.opaque")?,
    )
    .ok_or("gap")?;
    Ok(MailPageRecorded::new(
        stream,
        None,
        gap.cursor().clone(),
        vec![],
        vec![gap],
    )?)
}
#[test]
fn nmv2_local_progress_roundtrip_is_not_a_message_or_session_fact() -> TestResult {
    let fact = fact()?;
    assert_eq!(MailPageRecorded::decode(&fact.encode())?, fact);
    let kind = EventKind::MailPageRecordedV1;
    let mut store = EventStore::open_in_memory()?;
    let aggregate = AggregateId::Session("ses_v2".parse()?);
    store.elect_writer(&aggregate)?;
    let writer = store.fencing_token(&aggregate)?;
    let result = store.append(
        AppendInput {
            id: &"evt_wrong_family".parse()?,
            aggregate,
            writer,
            kind_name: kind.name(),
            version: kind.version(),
            created_ms: 17,
            data: &fact.encode(),
        },
        &mut [],
    );
    assert!(matches!(
        result,
        Err(WriteError::Decode(DecodeError::Form(_)))
    ));
    Ok(())
}
#[test]
fn nmv2_local_progress_rejects_unknown_gap_and_unemitted_checkpoint() -> TestResult {
    let fact = fact()?;
    for (field, value) in [
        ("transport", json!("future")),
        ("checkpoint", json!("unemitted")),
        ("unexpected", json!(true)),
    ] {
        let mut v = fact.encode();
        v[field] = value;
        assert!(MailPageRecorded::decode(&v).is_err());
    }
    let mut v = fact.encode();
    v["integrity_gaps"][0]["cause"] = json!("schema:unknown");
    assert!(MailPageRecorded::decode(&v).is_err());
    let mut v = fact.encode();
    v["integrity_gaps"][0]["byte_range"] = json!([4, 4]);
    assert!(MailPageRecorded::decode(&v).is_err());
    Ok(())
}

#[test]
fn local_decode_failures_are_distinct_bounded_progress_and_legacy_hash_is_unchanged() -> TestResult
{
    let original = fact()?;
    let legacy = original.encode();
    assert_eq!(legacy.as_object().ok_or("object")?.len(), 6);
    assert!(legacy.get("decode_failures").is_none());
    assert_eq!(MailPageRecorded::decode(&legacy)?.encode(), legacy);
    let cursor = ExclusiveSourceCursor::try_new("opaque-local-unknown-kind")?;
    let failure = MailDecodeFailure::unknown_kind(cursor.clone()).ok_or("failure")?;
    let recorded = MailPageRecorded::new_with_decode_failures(
        original.stream.clone(),
        None,
        cursor.clone(),
        vec![],
        vec![],
        vec![failure.clone()],
    )?;
    assert!(recorded.gaps().is_empty());
    assert!(recorded.messages().is_empty());
    assert_eq!(MailPageRecorded::decode(&recorded.encode())?, recorded);
    let payload = recorded.encode();
    assert_eq!(
        payload["decode_failures"],
        json!([{"cause":"unknown-kind","position":cursor.as_str()}])
    );
    for bad in [
        json!([]),
        json!([{"cause":"future","position":cursor.as_str()}]),
        json!([{"cause":"unknown-kind","position":cursor.as_str(),"start":0}]),
    ] {
        let mut value = payload.clone();
        value["decode_failures"] = bad;
        assert!(MailPageRecorded::decode(&value).is_err());
    }
    let mut value = payload;
    value["checkpoint"] = json!("unemitted");
    assert!(MailPageRecorded::decode(&value).is_err());
    let mut v1 = original.stream;
    v1.protocol = MailTransportVersion::V1;
    assert!(MailPageRecorded::new_with_decode_failures(
        v1,
        None,
        cursor,
        vec![],
        vec![],
        vec![failure]
    )
    .is_err());
    Ok(())
}
