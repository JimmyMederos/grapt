use super::*;
use grapt_types::{CompactionId, CompactionTrigger};

#[test]
fn scc_selection_rejects_corrupt_coordinates_before_history_lookup() -> Result<(), String> {
    let good = serde_json::json!({"session":"ses_scc_selection", "input":"msg_scc_selection",
        "compaction":"scc-selection", "from":1, "source_head":2});
    assert_eq!(Selection::decode(&good.to_string())?.encode(), good);
    for (field, value) in [
        ("session", serde_json::json!("msg_wrong_family")),
        ("input", serde_json::json!("ses_wrong_family")),
        ("compaction", serde_json::json!("x".repeat(257))),
        ("from", serde_json::json!(-1)),
        ("source_head", serde_json::Value::Null),
        ("extra", serde_json::json!(true)),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        assert!(
            Selection::decode(&bad.to_string()).is_err(),
            "accepted corrupt {field}"
        );
    }
    let diagnosed = Selection {
        session: "ses_scc_selection"
            .parse::<SessionId>()
            .map_err(|error| error.to_string())?,
        input: "msg_scc_selection"
            .parse::<MessageId>()
            .map_err(|error| error.to_string())?,
        compaction: CompactionId::new("scc-selection").ok_or("compaction")?,
        from: 1,
        source_head: 2,
        admission: Some(AdmissionDiagnosis {
            trigger: CompactionTrigger::PolicyThreshold,
            estimate_basis: "confirmed-prefix",
            estimate: 114_000,
            rebuilt_estimate: Some(22_000),
            budget: 128_000,
            removed_bytes: 80_000,
            retained_bytes: 34_000,
        }),
        server: None,
        summary_plan: None,
    }
    .encode();
    assert_eq!(
        Selection::decode(&diagnosed.to_string())?.encode(),
        diagnosed
    );
    let mut legacy = diagnosed.clone();
    legacy["admission"]
        .as_object_mut()
        .ok_or("diagnosed admission is not an object")?
        .remove("rebuiltEstimate");
    assert_eq!(Selection::decode(&legacy.to_string())?.encode(), legacy);
    for (field, value) in [
        ("trigger", serde_json::json!("guess")),
        ("estimateBasis", serde_json::json!("assumed")),
        ("estimate", serde_json::json!(-1)),
        ("rebuiltEstimate", serde_json::json!(-1)),
        ("budget", serde_json::Value::Null),
        ("removedBytes", serde_json::json!("many")),
        ("retainedBytes", serde_json::json!(-2)),
        ("extra", serde_json::json!(true)),
    ] {
        let mut bad = diagnosed.clone();
        bad["admission"][field] = value;
        assert!(
            Selection::decode(&bad.to_string()).is_err(),
            "accepted corrupt admission {field}"
        );
    }
    Ok(())
}

/// SC-CACHE-07: every summary plan round-trips on the
/// selection, a selection written before the field still decodes, and an
/// unknown or non-string plan is refused rather than read as warm.
#[test]
fn cache07_the_summary_plan_round_trips_and_an_unknown_plan_is_refused() -> Result<(), String> {
    let good = serde_json::json!({"session":"ses_cache07_plan", "input":"msg_cache07_plan",
        "compaction":"cache07-plan", "from":1, "source_head":2});
    assert_eq!(Selection::decode(&good.to_string())?.summary_plan, None);
    for plan in SummaryPlan::ALL {
        let mut with = good.clone();
        with["summaryPlan"] = plan.name().into();
        let decoded = Selection::decode(&with.to_string())?;
        assert_eq!(decoded.summary_plan, Some(plan));
        assert_eq!(decoded.encode(), with);
    }
    assert_eq!(
        SummaryPlan::ColdHostedToolOffered.name(),
        "cold:hosted-tool-offered"
    );
    for bad in [
        serde_json::json!("cold:retry"),
        serde_json::json!("hot"),
        serde_json::json!(""),
        serde_json::json!(1),
        serde_json::Value::Null,
    ] {
        let mut with = good.clone();
        with["summaryPlan"] = bad.clone();
        assert!(
            Selection::decode(&with.to_string()).is_err(),
            "accepted summary plan {bad}"
        );
    }
    Ok(())
}
