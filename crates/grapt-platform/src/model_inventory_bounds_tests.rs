use super::*;
use serde_json::json;

#[test]
fn account_count_is_refused_before_opening_any_snapshot() -> Result<(), Box<dyn std::error::Error>>
{
    let account = InventoryAccount {
        provider: ProviderId::new("openai").ok_or("provider")?,
        catalog_provider: ProviderId::new("openai").ok_or("catalog provider")?,
        label: None,
        discovery: "account-models.json".into(),
        metadata: Metadata::Catalog,
        shape: DiscoveryShape::Codex,
        sign_in: None,
    };
    // A NUL path cannot be opened on either supported platform. A filesystem
    // error here means the count guard ran too late.
    let root = Path::new("\0");
    for (accounts, expected) in [
        (
            Vec::new(),
            "an inventory needs at least one configured account",
        ),
        (
            vec![account; MAX_ACCOUNTS + 1],
            "configured account count exceeds its bound",
        ),
    ] {
        let error = ModelInventory::load(root, &accounts, None)
            .err()
            .ok_or("admitted")?;
        assert_eq!(error.to_string(), expected);
    }
    Ok(())
}

fn model() -> Result<ConnectedModel, Box<dyn std::error::Error>> {
    Ok(ConnectedModel {
        provider: ProviderId::new("openai").ok_or("provider")?,
        id: ModelId::new("first").ok_or("model")?,
        metadata: json!({"id":"first","family":"first"}),
        context: Some(1000),
        variants: Vec::new(),
        effort_passthrough: false,
        default_variant: None,
        responses: ResponsesCapabilities::default(),
        thinking: None,
        images: ImageCapabilities::default(),
    })
}

#[test]
fn variant_expansion_counts_against_the_record_bound() -> Result<(), Box<dyn std::error::Error>> {
    let mut inventory = ModelInventory {
        providers: BTreeMap::new(),
        connected: Vec::new(),
        available: vec![model()?; MAX_ISSUABLE_RECORDS / 2],
        sign_ins: Default::default(),
    };
    let low = ModelVariantId::new("low").ok_or("variant")?;
    for model in &mut inventory.available {
        model.variants.push(low.clone());
    }
    assert_eq!(inventory.records()?.len(), MAX_ISSUABLE_RECORDS);
    let first = inventory.available.first_mut().ok_or("first")?;
    first
        .variants
        .push(ModelVariantId::new("high").ok_or("variant")?);
    let refusal = inventory.records().err().ok_or("admitted excess variant")?;
    assert!(matches!(
        refusal,
        InventoryError::ExceedBound {
            what: "configured accounts",
            bound: "the issuable record bound"
        }
    ));
    assert_eq!(
        refusal.to_string(),
        "configured accounts exceed the issuable record bound"
    );
    Ok(())
}

#[test]
fn model_admission_refuses_before_retaining_an_excess_row() -> Result<(), Box<dyn std::error::Error>>
{
    let model = model()?;
    let mut available = vec![model.clone(); MAX_ISSUABLE_RECORDS - 1];
    let metadata = serde_json::Map::from_iter([("first".into(), model.metadata.clone())]);
    let account = json!({"models":[{
        "slug":"first", "context_window":1000, "supported_reasoning_levels":[]
    }]});
    ModelInventory::admit_account(
        &model.provider,
        &metadata,
        &account,
        Metadata::Catalog,
        &mut available,
    )?;
    assert_eq!(available.len(), MAX_ISSUABLE_RECORDS);
    let refusal = ModelInventory::admit_account(
        &model.provider,
        &metadata,
        &account,
        Metadata::Catalog,
        &mut available,
    )
    .err()
    .ok_or("the excess model was admitted")?;
    assert!(matches!(
        refusal,
        InventoryError::ExceedBound {
            what: "configured accounts",
            bound: "the issuable model bound"
        }
    ));
    assert_eq!(
        refusal.to_string(),
        "configured accounts exceed the issuable model bound"
    );
    assert_eq!(available.len(), MAX_ISSUABLE_RECORDS);
    Ok(())
}

#[test]
fn bundled_inventory_keeps_only_connected_model_maps() -> Result<(), Box<dyn std::error::Error>> {
    let root = crate::tmp_guard::Dir::new("inventory-bundled")?;
    std::fs::write(
        root.join("model-catalog.json"),
        grapt_connections::catalog::bundled()?,
    )?;
    std::fs::write(root.join("listing.json"), br#"{"data":[{"id":"o3-mini"}]}"#)?;
    let provider = ProviderId::new("openai").ok_or("provider")?;
    let account = InventoryAccount {
        provider: provider.clone(),
        catalog_provider: provider,
        label: None,
        discovery: "listing.json".into(),
        metadata: Metadata::Catalog,
        shape: DiscoveryShape::ProviderList,
        sign_in: None,
    };
    let inventory = ModelInventory::load(&root, &[account], None)?;
    assert_eq!(inventory.providers.len(), 235);
    assert_eq!(
        inventory.providers["openai"]["models"]["o3-mini"]["id"],
        "o3-mini"
    );
    assert!(inventory
        .providers
        .iter()
        .all(|(id, row)| row["id"] == *id && (id == "openai" || row.get("models").is_none())));
    Ok(())
}
