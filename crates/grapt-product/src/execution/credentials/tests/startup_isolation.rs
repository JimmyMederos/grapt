//! An additional account whose sign-in cannot be renewed must not stop a
//! start whose primary account is healthy; the primary's own failure still does.
use super::*;

/// The startup clock two hours on: the `work` sign-in has expired, while the
/// primary keeps more than the proactive renewal margin.
#[derive(Debug)]
struct Later;
impl ClockAuthority for Later {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(NOW + 2 * HOUR)
    }
}

/// A loopback token issuer that refuses every refresh grant as invalid.
async fn refusing_issuer() -> TestResult<Issuer> {
    let body = r#"{"error":"invalid_grant"}"#;
    let refusal = format!(
        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    Issuer::start(vec![refusal; 2]).await
}

async fn renew_at_later(
    profile: &Profile,
    issuer: &Issuer,
) -> TestResult<
    Result<crate::compose::renewal::StartupRenewal, crate::product_refusal::ProductRefusal>,
> {
    let config = grapt_platform::PublishedConfig::load(&profile.0)?;
    let client = client(Some(Duration::from_secs(3)))?;
    Ok(crate::compose::renewal::renew(
        &profile.0,
        &config,
        None,
        &client,
        &issuer.base,
        Arc::new(Later),
    )
    .await)
}

#[tokio::test]
async fn an_unrenewable_additional_sign_in_does_not_stop_a_healthy_primary() -> TestResult {
    let (profile, files) = two_connection_profile("startup-isolated-secondary").await?;
    let primary = chatgpt::load(&profile.0)?;
    let work = files.load(&profile.0)?;
    let issuer = refusing_issuer().await?;
    let startup = renew_at_later(&profile, &issuer).await??;
    // Start never asks the issuer for the expired work sign-in.
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 0);
    assert_eq!(chatgpt::load(&profile.0)?, primary);
    assert_eq!(files.load(&profile.0)?, work);
    // Ordinary platform startup proceeds on the primary account. The work
    // account stays configured, so grapt login can repair it explicitly.
    let mut parts = PlatformOwner::prepare(&profile.0)?.into_provider_parts()?;
    let secondary = startup.apply(&mut parts)?;
    let catalog = crate::providers::catalog::CatalogProjection::production(
        &profile.0,
        parts.targets(),
        parts.credential(),
        &secondary,
    )?;
    let rows = crate::providers::model_inventory::models(&catalog);
    let rows = rows.as_array().ok_or("model rows")?;
    for (id, enabled) in [("work", false), ("openai", true)] {
        assert!(rows
            .iter()
            .any(|r| r["providerID"] == id && r["enabled"] == enabled));
    }
    let (bound, unbound) = secondary.into_parts();
    assert!(unbound.is_empty() && bound.iter().any(|(id, _)| id.as_str() == "work"));
    let (_store, targets, _, _authority, _) = parts.into_components();
    assert_eq!(targets.issue()?.provider().as_str(), "openai");

    // The same refusal for the primary account still refuses the start.
    let profile = Profile::new("startup-refused-primary", NOW + HOUR)?;
    let issuer = refusing_issuer().await?;
    let refusal = renew_at_later(&profile, &issuer).await?.err();
    assert!(refusal.is_some_and(|refusal| refusal.to_string().contains("expired")));
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn a_repaired_secondary_does_not_inherit_startup_expiry() -> TestResult {
    let (profile, files) = two_connection_profile("startup-repaired-secondary").await?;
    let startup = renew_at_later(&profile, &refusing_issuer().await?).await??;
    chatgpt::complete_sign_in_with_files(
        &profile.0,
        &files,
        &tokens("account-a", "work-repaired", NOW + 72 * HOUR),
        Later.now(),
    )
    .await?;
    let mut parts = PlatformOwner::prepare(&profile.0)?.into_provider_parts()?;
    let secondary = startup.apply(&mut parts)?;
    let work = grapt_types::ProviderId::new("work").ok_or("work provider")?;
    assert!(!secondary
        .availability()
        .get(&work)
        .ok_or("missing secondary")?
        .load(Ordering::Relaxed));
    Ok(())
}

#[tokio::test]
async fn an_expired_secondary_is_not_exchanged_at_start_and_cannot_be_promoted() -> TestResult {
    let (profile, _) = two_connection_profile("changed-secondary").await?;
    // A foreign answer can only reach a request, whose renewal refuses it.
    let foreign = Issuer::start(vec![answer_for("account-b", NOW + 72 * HOUR)]).await?;
    renew_at_later(&profile, &foreign).await??;
    assert_eq!(foreign.calls.load(Ordering::SeqCst), 0);
    let startup = renew_at_later(&profile, &refusing_issuer().await?).await??;
    let path = profile.0.join("grapt.jsonc");
    let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    config["default_model"] = serde_json::json!({"providerID":"work","id":"gpt-5.6"});
    std::fs::write(path, config.to_string())?;
    let mut parts = PlatformOwner::prepare(&profile.0)?.into_provider_parts()?;
    assert!(startup.apply(&mut parts).is_err());
    Ok(())
}
