//! The typed inventory refusals keep their exact legacy diagnostics, and the
//! filesystem and JSON causes stay reachable through [`std::error::Error::source`].
use super::*;
use serde_json::json;

fn refusal<T>(result: Result<T, InventoryError>) -> InventoryError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("expected a refusal"),
    }
}

use crate::tmp_guard::Dir;

#[test]
fn first_run_compositions_are_named_by_their_exact_diagnostic() {
    let error = refusal(ModelInventory::first_run(
        json!({}),
        json!({}),
        "unknown-provider",
        "unknown-source",
        "unknown-family",
    ));
    assert!(matches!(error, InventoryError::UnsupportedComposition));
    assert_eq!(
        error.to_string(),
        "first-run catalog composition is not supported"
    );
}

#[test]
fn reasoning_refusals_keep_their_exact_diagnostics() {
    let error = refusal(offered_variants(
        "openai",
        "any",
        &json!({"supported_reasoning_levels": "nope"}),
        None,
    ));
    assert!(matches!(
        error,
        InventoryError::NotArray("model reasoning levels")
    ));
    assert_eq!(error.to_string(), "model reasoning levels are not an array");

    let error = refusal(offered_variants(
        "openai",
        "any",
        &json!({"supported_reasoning_levels": [{"effort": "high"}, {"effort": "high"}]}),
        None,
    ));
    assert!(matches!(
        error,
        InventoryError::Repeated("model reasoning level")
    ));
    assert_eq!(error.to_string(), "model reasoning level is repeated");

    let error = refusal(offered_variants(
        "openai",
        "any",
        &json!({"supported_reasoning_levels": [{"effort": ""}]}),
        None,
    ));
    assert!(matches!(
        error,
        InventoryError::Invalid("reasoning effort identity")
    ));
    assert_eq!(error.to_string(), "reasoning effort identity is invalid");
}

#[test]
fn reasoning_shape_refusals_keep_their_exact_diagnostics() -> Result<(), Box<dyn std::error::Error>>
{
    let provider = ProviderId::new("openai").ok_or("provider")?;
    let error = refusal(ModelInventory::compose(
        json!({"openai": {"id": "openai", "models": {"m": {"id": "m"}}}}),
        vec![(
            provider,
            json!({"models": [{"slug": "m", "context_window": 1000}]}),
            Metadata::Catalog,
            DiscoveryShape::Codex,
        )],
    ));
    assert!(matches!(
        error,
        InventoryError::HasNo {
            what: "account model",
            missing: "reasoning-level array"
        }
    ));
    assert_eq!(
        error.to_string(),
        "account model has no reasoning-level array"
    );
    Ok(())
}

#[test]
fn anthropic_thinking_refusals_keep_their_exact_diagnostics() {
    let error = refusal(thinking::mode(
        "claude-opus-5-5",
        &json!({"capabilities": {"thinking": {"supported": "true"}}}),
    ));
    assert!(matches!(
        error,
        InventoryError::HasInvalid {
            what: "account model",
            field: "thinking capabilities"
        }
    ));
    assert_eq!(
        error.to_string(),
        "account model has invalid thinking capabilities"
    );

    let error = refusal(thinking::mode(
        "claude-opus-5-5",
        &json!({"capabilities": {"thinking": {"supported": true,
            "types": {"adaptive": {"supported": "true"}}}}}),
    ));
    assert!(matches!(
        error,
        InventoryError::ThinkingSupportInvalid { kind: "adaptive" }
    ));
    assert_eq!(
        error.to_string(),
        "account model has invalid adaptive thinking support"
    );
}

#[test]
fn chatgpt_windows_keep_their_exact_diagnostics() {
    let error = refusal(ModelInventory::chatgpt_listing(
        json!({"openai": {"id": "openai", "models": {}}}),
        json!({"models": [{"slug": "gpt-future", "context_window": null,
            "supported_reasoning_levels": []}]}),
    ));
    assert!(matches!(
        error,
        InventoryError::HasNo {
            what: "ChatGPT model",
            missing: "declared standard context window"
        }
    ));
    assert_eq!(
        error.to_string(),
        "ChatGPT model has no declared standard context window"
    );

    let error = refusal(ModelInventory::chatgpt_listing(
        json!({"openai": {"id": "openai", "models": {}}}),
        json!({"models": [{"slug": "gpt-5.5", "context_window": 0,
            "supported_reasoning_levels": []}]}),
    ));
    assert!(matches!(error, InventoryError::ChatGptWindowInvalid));
    assert_eq!(
        error.to_string(),
        "ChatGPT context window must be a bounded positive integer"
    );
}

#[test]
fn listed_limits_keep_their_exact_diagnostics() {
    let error = refusal(ModelInventory::first_run(
        json!({"openai": {"id": "openai", "models": {}}}),
        json!({"data": [{"id": "model-a", "max_model_len": 0}]}),
        "openai",
        "models.dev-openai",
        "openai-responses",
    ));
    assert!(matches!(
        error,
        InventoryError::HasAnInvalid {
            what: "a listed model",
            field: "provider max_model_len"
        }
    ));
    assert_eq!(
        error.to_string(),
        "a listed model has an invalid provider max_model_len"
    );

    let error = refusal(ModelInventory::first_run(
        json!({"openai": {"id": "openai", "models": {
            "model-a": {"id": "model-a", "limit": "unreadable"}}}}),
        json!({"data": [{"id": "model-a"}]}),
        "openai",
        "models.dev-openai",
        "openai-responses",
    ));
    assert!(matches!(error, InventoryError::NotObject("model limits")));
    assert_eq!(error.to_string(), "model limits is not an object");
}

#[test]
fn catalog_shape_refusals_keep_their_exact_diagnostics() -> Result<(), Box<dyn std::error::Error>> {
    let provider = ProviderId::new("openai").ok_or("provider")?;
    let account = json!({"models": [{"slug": "m", "context_window": 1000,
        "supported_reasoning_levels": []}]});
    let error = refusal(ModelInventory::compose(
        json!([]),
        vec![(
            provider.clone(),
            account.clone(),
            Metadata::Catalog,
            DiscoveryShape::Codex,
        )],
    ));
    assert!(matches!(error, InventoryError::CatalogNotObject));
    assert_eq!(error.to_string(), "model catalog must be an object");

    let error = refusal(ModelInventory::compose(
        json!({"openai": {"id": "impostor", "models": {}}}),
        vec![(provider, account, Metadata::Catalog, DiscoveryShape::Codex)],
    ));
    assert!(matches!(
        error,
        InventoryError::ProviderIdentityDisagrees { .. }
    ));
    assert_eq!(
        error.to_string(),
        "catalog provider identity disagrees with key openai"
    );
    Ok(())
}

#[test]
fn duplicate_account_claims_keep_their_exact_diagnostic() -> Result<(), Box<dyn std::error::Error>>
{
    let provider = ProviderId::new("openai").ok_or("provider")?;
    let account = json!({"models": [{"slug": "m", "context_window": 1000,
        "supported_reasoning_levels": []}]});
    let error = refusal(ModelInventory::compose(
        json!({"openai": {"id": "openai", "models": {"m": {"id": "m", "family": "m"}}}}),
        vec![
            (
                provider.clone(),
                account.clone(),
                Metadata::Catalog,
                DiscoveryShape::Codex,
            ),
            (provider, account, Metadata::Catalog, DiscoveryShape::Codex),
        ],
    ));
    assert!(matches!(error, InventoryError::DuplicateProviderClaim(_)));
    assert_eq!(
        error.to_string(),
        "two configured accounts both claim provider openai"
    );
    Ok(())
}

#[test]
fn missing_context_windows_keep_their_exact_diagnostic() -> Result<(), Box<dyn std::error::Error>> {
    let provider = ProviderId::new("openai").ok_or("provider")?;
    let error = refusal(ModelInventory::compose(
        json!({"openai": {"id": "openai", "models": {"m": {"id": "m"}}}}),
        vec![(
            provider,
            json!({"models": [{"slug": "m", "supported_reasoning_levels": []}]}),
            Metadata::Catalog,
            DiscoveryShape::Codex,
        )],
    ));
    assert!(matches!(
        error,
        InventoryError::HasNo {
            what: "account model",
            missing: "positive context window"
        }
    ));
    assert_eq!(
        error.to_string(),
        "account model has no positive context window"
    );
    Ok(())
}

#[test]
fn capability_flags_keep_their_exact_diagnostics() {
    let error = refusal(account_capabilities(
        &json!({"use_responses_lite": "yes"}),
        &json!({}),
    ));
    assert!(matches!(
        error,
        InventoryError::NotABoolean {
            key: "use_responses_lite"
        }
    ));
    assert_eq!(
        error.to_string(),
        "account model use_responses_lite is not a boolean"
    );
}

#[test]
fn image_modalities_keep_their_exact_diagnostics() {
    let error = refusal(image_capabilities::supports_images(
        &json!({"modalities": "unreadable"}),
        None,
    ));
    assert!(matches!(
        error,
        InventoryError::NotObject("model modalities")
    ));
    assert_eq!(error.to_string(), "model modalities is not an object");
}

#[test]
fn discovery_names_keep_their_exact_diagnostics() {
    let error = refusal(discovery_name(""));
    assert!(matches!(
        error,
        InventoryError::OutsideBound("account discovery file name")
    ));
    assert_eq!(
        error.to_string(),
        "account discovery file name is outside its bound"
    );

    let error = refusal(discovery_name("../secret.json"));
    assert!(matches!(
        error,
        InventoryError::DiscoveryNameNotPlain { .. }
    ));
    assert_eq!(
        error.to_string(),
        "account discovery file name \"../secret.json\" is not a plain name"
    );

    assert!(matches!(
        discovery_name("account-models.json"),
        Ok(name) if name == "account-models.json"
    ));
}

#[test]
fn account_guards_run_before_any_snapshot_opens() {
    // A NUL path cannot be opened on either supported platform, so the count
    // guard must have refused before the filesystem was consulted.
    let error = refusal(ModelInventory::load(Path::new("\0"), &[], None));
    assert!(matches!(error, InventoryError::NoAccounts));
    assert_eq!(
        error.to_string(),
        "an inventory needs at least one configured account"
    );
}

#[test]
fn snapshot_reads_keep_their_filesystem_and_json_causes() -> Result<(), Box<dyn std::error::Error>>
{
    let scratch = Dir::new("typed-errors")?;
    let root = scratch.as_path();
    let account = InventoryAccount {
        provider: ProviderId::new("openai").ok_or("provider")?,
        catalog_provider: ProviderId::new("openai").ok_or("catalog provider")?,
        label: None,
        discovery: "account-models.json".into(),
        metadata: Metadata::Catalog,
        shape: DiscoveryShape::Codex,
        sign_in: None,
    };

    let error = refusal(ModelInventory::load(
        root,
        std::slice::from_ref(&account),
        None,
    ));
    assert!(matches!(error, InventoryError::Unreadable { .. }));
    assert!(error
        .to_string()
        .starts_with("model-catalog.json is unreadable: "));
    assert!(std::error::Error::source(&error)
        .is_some_and(|cause| cause.downcast_ref::<std::io::Error>().is_some()));

    std::fs::write(root.join("model-catalog.json"), b"{not json")?;
    let error = refusal(ModelInventory::load(root, &[account], None));
    assert!(matches!(error, InventoryError::Malformed { .. }));
    assert!(error
        .to_string()
        .starts_with("model-catalog.json is malformed: "));
    assert!(std::error::Error::source(&error)
        .is_some_and(|cause| cause.downcast_ref::<serde_json::Error>().is_some()));
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_directory_snapshot_refuses_by_name() -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Dir::new("typed-directory")?;
    let root = scratch.as_path();
    std::fs::create_dir(root.join("model-catalog.json"))?;
    let account = InventoryAccount {
        provider: ProviderId::new("openai").ok_or("provider")?,
        catalog_provider: ProviderId::new("openai").ok_or("catalog provider")?,
        label: None,
        discovery: "account-models.json".into(),
        metadata: Metadata::Catalog,
        shape: DiscoveryShape::Codex,
        sign_in: None,
    };
    let error = refusal(ModelInventory::load(root, &[account], None));
    assert!(matches!(error, InventoryError::NotAFile { .. }));
    assert_eq!(
        error.to_string(),
        "model-catalog.json is not a regular file"
    );
    Ok(())
}

#[test]
fn catalog_model_reads_keep_their_exact_diagnostics() -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Dir::new("typed-catalog")?;
    let root = scratch.as_path();

    assert!(matches!(catalog_model(root, "openai", "any"), Ok(None)));

    std::fs::create_dir(root.join("model-catalog.json"))?;
    let error = refusal(catalog_model(root, "openai", "any"));
    assert!(matches!(error, InventoryError::NotAFile { ref name } if name == "model-catalog.json"));
    assert_eq!(
        error.to_string(),
        "model-catalog.json is not a regular file"
    );
    std::fs::remove_dir(root.join("model-catalog.json"))?;

    std::fs::write(
        root.join("model-catalog.json"),
        br#"{"openai":{"id":"openai","models":{"m1":{"id":"other"}}}}"#,
    )?;
    let error = refusal(catalog_model(root, "openai", "m1"));
    assert!(matches!(
        error,
        InventoryError::CatalogModelIdentityDisagrees { .. }
    ));
    assert_eq!(
        error.to_string(),
        "model catalog identity for openai/m1 disagrees with its listing key"
    );
    let path = root.join("model-catalog.json");
    std::fs::write(
        &path,
        br#"{"p/q":{"models":{"x~y":null,"x~y":{"id":"x~y"}}}}"#,
    )?;
    assert_eq!(
        catalog_model(root, "p/q", "x~y")?,
        Some(json!({"id":"x~y"}))
    );
    std::fs::write(&path, br#"{"p":{"models":[{"id":"0"}]}}"#)?;
    assert_eq!(catalog_model(root, "p", "0")?, Some(json!({"id":"0"})));
    let invalid = br#"{"p":{"models":{"x":{"id":"x"}}},"other":{"models":{"y":1e400}}}"#;
    std::fs::write(&path, invalid)?;
    let error = refusal(catalog_model(root, "p", "x"));
    assert!(matches!(error, InventoryError::Malformed { .. }));
    assert_eq!(
        error.to_string(),
        format!(
            "model-catalog.json is malformed: {}",
            serde_json::from_slice::<Value>(invalid)
                .err()
                .ok_or("accepted invalid number")?
        )
    );
    Ok(())
}

// Windows maps a path through a regular file to NotFound, which the catalog
// reader classifies as an absent catalog; the unreadable-catalog cause is
// only observable where that path error stays distinct from absence.
#[cfg(not(windows))]
#[test]
fn an_unreadable_catalog_root_keeps_its_io_cause() -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Dir::new("typed-catalog-file")?;
    let root = scratch.as_path();
    let file = root.join("not-a-directory");
    std::fs::write(&file, b"x")?;
    let error = refusal(catalog_model(&file, "openai", "any"));
    assert!(matches!(
        error,
        InventoryError::Unreadable { ref name, .. } if name == "model-catalog.json"
    ));
    assert!(error
        .to_string()
        .starts_with("model-catalog.json is unreadable: "));
    assert!(std::error::Error::source(&error)
        .is_some_and(|cause| cause.downcast_ref::<std::io::Error>().is_some()));
    Ok(())
}

#[test]
fn io_wrapped_refusals_keep_their_filesystem_cause() {
    use std::error::Error;

    // Transparent forwarding would skip these wrappers past their own cause;
    // the explicit source keeps the io::Error itself reachable, and the
    // message stays byte-identical to the inner error's.
    let error = InventoryError::Io {
        step: "read",
        source: std::io::Error::other("witness read failure"),
    };
    assert_eq!(error.to_string(), "witness read failure");
    assert!(
        Error::source(&error).is_some_and(|cause| cause.downcast_ref::<std::io::Error>().is_some())
    );

    let error = InventoryError::Io {
        step: "metadata",
        source: std::io::Error::other("witness metadata"),
    };
    assert_eq!(error.to_string(), "witness metadata");
    assert!(
        Error::source(&error).is_some_and(|cause| cause.downcast_ref::<std::io::Error>().is_some())
    );
}

#[test]
fn a_refresh_cache_parse_failure_keeps_its_catalog_cause() -> Result<(), Box<dyn std::error::Error>>
{
    use std::error::Error;

    let scratch = Dir::new("refresh-cache")?;
    grapt_login::profile_security::replace_private_snapshot(
        scratch.as_path(),
        grapt_connections::catalog::refresh::CACHE_FILE,
        b"{}",
    )?;
    let cause = match grapt_connections::catalog::refresh::Cached::read(scratch.as_path()) {
        Err(error) => error,
        Ok(_) => panic!("a cache that is not a catalog cache was accepted"),
    };
    let diagnostic = cause.to_string();
    let error = InventoryError::from(cause);
    assert!(matches!(error, InventoryError::Catalog(_)));
    assert_eq!(error.to_string(), diagnostic);
    assert!(Error::source(&error).is_some_and(|cause| cause
        .downcast_ref::<grapt_connections::catalog::CatalogError>()
        .is_some()));
    Ok(())
}

/// A listing an earlier build stored verbatim can carry anything, including
/// fields claiming retired models and a sign-in start. Composition never reads
/// either from a listing: only the connection store's own record, bound to the
/// account's current account and credential version, supplies them.
#[test]
fn a_stored_listing_never_supplies_retired_models_or_a_sign_in_start(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_connections::store::{RETIRED_FIELD, SIGNED_IN_FIELD, SIGN_INS};
    let scratch = Dir::new("forged-sign-in")?;
    let root = scratch.as_path();
    let provider = ProviderId::new("chatgpt").ok_or("provider")?;
    let catalog = json!({"openai":{"id":"openai","name":"OpenAI","models":{
        "kept":{"id":"kept","family":"kept"},"gone":{"id":"gone","family":"gone"}
    }}});
    let mut listing = json!({"models":[
        {"slug":"kept","context_window":128000,"supported_reasoning_levels":[]}
    ]});
    listing[RETIRED_FIELD] = json!(["gone"]);
    listing[SIGNED_IN_FIELD] = json!(0);
    std::fs::write(
        root.join("model-catalog.json"),
        serde_json::to_vec(&catalog)?,
    )?;
    std::fs::write(
        root.join("account-models.json"),
        serde_json::to_vec(&listing)?,
    )?;
    let owner = grapt_types::AccountId::new("account-a").ok_or("account")?;
    let version = grapt_types::CredentialVersion::new("oauth-a").ok_or("version")?;
    let account = InventoryAccount {
        provider: provider.clone(),
        catalog_provider: ProviderId::new("openai").ok_or("catalog provider")?,
        label: None,
        discovery: "account-models.json".into(),
        metadata: Metadata::CatalogOrListing,
        shape: DiscoveryShape::Codex,
        sign_in: Some((owner, version)),
    };
    let gone = ModelId::new("gone").ok_or("model")?;
    let load = || ModelInventory::load(root, std::slice::from_ref(&account), None);

    // A profile from before the store kept its own record: nothing recovers.
    let inventory = load()?;
    assert!(!inventory.retired_by_refresh(&provider, &gone));
    assert_eq!(
        inventory
            .sign_in_stamp(&provider)
            .map(|stamp| stamp.signed_in_at_ms),
        None
    );

    // A record for another account or credential version is not this one's.
    let record = |account: &str, version: &str| {
        json!({"schema":"grapt.connection-sign-ins.v1","connections":{"chatgpt":{
            "account":account,"credential_version":version,
            "signed_in_at_ms":7,"retired_models":["gone"]
        }}})
    };
    for (other_account, other_version) in [("account-b", "oauth-a"), ("account-a", "oauth-b")] {
        grapt_login::profile_security::replace_private_file(
            root,
            SIGN_INS,
            &serde_json::to_vec(&record(other_account, other_version))?,
        )?;
        let inventory = load()?;
        assert!(!inventory.retired_by_refresh(&provider, &gone));
        assert_eq!(
            inventory
                .sign_in_stamp(&provider)
                .map(|stamp| stamp.signed_in_at_ms),
            None
        );
    }

    // The store's own record for this sign-in is the only source.
    grapt_login::profile_security::replace_private_file(
        root,
        SIGN_INS,
        &serde_json::to_vec(&record("account-a", "oauth-a"))?,
    )?;
    let inventory = load()?;
    assert!(inventory.retired_by_refresh(&provider, &gone));
    assert_eq!(
        inventory
            .sign_in_stamp(&provider)
            .map(|stamp| stamp.signed_in_at_ms),
        Some(7)
    );
    Ok(())
}
