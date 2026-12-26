//! The compressed image form restores the reviewed catalog byte for byte.
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn bundled_catalog_restores_the_reviewed_json_exactly_from_a_smaller_image_form() -> TestResult {
    let reviewed: &[u8] = include_bytes!("models.dev-2026-11-03.json");
    assert_eq!(bundled()?, reviewed);
    assert!(
        BUNDLED_GZIP.len() * 4 < reviewed.len(),
        "{} compressed bytes for {} catalog bytes",
        BUNDLED_GZIP.len(),
        reviewed.len()
    );
    Ok(())
}

#[test]
fn indexed_providers_and_models_match_full_parsing_in_order() -> TestResult {
    let Value::Object(mut expected) = serde_json::from_slice(&bundled()?)? else {
        return Err("missing bundled providers".into());
    };
    let supplement: BTreeMap<String, Value> =
        serde_json::from_slice(include_bytes!("models.dev-2026-12-04-supplement.json"))?;
    for (id, row) in supplement {
        if let Some(provider) = expected.get_mut(&id) {
            let models = provider["models"].as_object_mut().ok_or("missing models")?;
            for (key, model) in row["models"]
                .as_object()
                .ok_or("missing supplement models")?
            {
                models.entry(key).or_insert_with(|| model.clone());
            }
        }
    }

    let actual = snapshot()?;
    assert!(actual.keys().eq(expected.keys()));
    for (id, provider) in actual {
        let row = &expected[id];
        assert!(
            provider
                .models()
                .ok_or("missing model index")?
                .keys()
                .eq(row["models"]
                    .as_object()
                    .ok_or("missing provider models")?
                    .keys()),
            "{id}"
        );
        assert_eq!(
            serde_json::to_vec(&provider.materialize()?)?,
            serde_json::to_vec(row)?,
            "{id}"
        );
    }
    Ok(())
}

#[test]
fn only_the_last_models_field_can_supply_an_index() -> TestResult {
    let bytes = br#"{
        "a":null,"a":{"models":false,"models":{"m":1,"m":2}},
        "b":{"models":{"old":1},"models":["other"]},
        "openai":{"models":null},
        "google":{"name":"no models"},
        "unrelated":42,
        "other":{"models":"opaque"}
    }"#;
    let expected: BTreeMap<String, Value> = serde_json::from_slice(bytes)?;
    let actual = index_snapshot(bytes)?;
    assert!(actual.keys().eq(expected.keys()));
    for (id, provider) in actual {
        assert_eq!(provider.models().is_some(), id == "a");
        assert_eq!(provider.materialize()?, expected[&id]);
    }
    Ok(())
}

#[test]
fn indexing_checks_even_overwritten_records_at_the_original_depth() -> TestResult {
    for raw in [
        "1e400",
        r#""\ud800""#,
        r#"{"\udfff":1}"#,
        &format!("{}0{}", "[".repeat(125), "]".repeat(125)),
    ] {
        let bytes = format!(r#"{{"p":{{"models":{{"m":{raw},"m":null}}}}}}"#);
        let cause = serde_json::from_str::<Value>(&bytes)
            .err()
            .ok_or("accepted invalid JSON")?;
        let Err(CatalogError::Parse(message, Some(actual))) = index_snapshot(bytes.as_bytes())
        else {
            return Err("invalid bundled model must fail at initialization".into());
        };
        assert_eq!(message, "bundled model catalog is invalid");
        assert_eq!(actual.to_string(), cause.to_string());
    }
    Ok(())
}
