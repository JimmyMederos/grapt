//! A call's own read limit holds in process, and a refusal past it keeps its
//! status.
use std::{error::Error, sync::Arc};

use grapt_api::auth::{AuthenticationPolicyVersion, SubjectId};
use grapt_api::auth_basic::BasicAuthVerifier;
use grapt_api::directory::{MaxPrincipalMappings, SeatDirectoryEntry, SeatPrincipalDirectory};
use grapt_api::router::{ApiRouterBuilder, MaxRouterModules, RouteMethod, RoutePath};
use grapt_api::{AuthenticatedApiService, LocalHost, MaxRequestBodyBytes, SeatTrustBoundary};
use grapt_client::contract::Operation;
use grapt_client::http::BasicCredential;
use grapt_types::{ClockAuthority, DeterministicAuthorities, IdAuthority, IdToken, Timestamp};
use http::StatusCode;

use crate::client::{route, ApiClient, ApiClientError};
use crate::CliLimits;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Debug)]
struct FixedClock;

impl ClockAuthority for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(1_700_000_000_000)
    }
}

#[derive(Debug)]
struct FixedIds;

impl IdAuthority for FixedIds {
    fn mint(&self) -> IdToken {
        IdToken::new("in-process-unit-id").unwrap_or_else(|| panic!("fixture id"))
    }
}

/// Projects answer 2 KiB with success; models answer 2 KiB refused.
fn client() -> Result<ApiClient, Box<dyn std::error::Error>> {
    let authorities = DeterministicAuthorities::new(&FixedClock, &FixedIds);
    let directory = SeatPrincipalDirectory::configure(
        vec![SeatDirectoryEntry::new(
            SubjectId::try_new("alpha")?,
            grapt_types::SeatRecipientId::try_new("seat-alpha")?,
        )],
        MaxPrincipalMappings::try_new(4)?,
        &authorities,
    )?;
    let boundary = SeatTrustBoundary::with_injected_basic_verifier(
        AuthenticationPolicyVersion::try_new("basic-auth-policy-v1")?,
        directory,
        BasicAuthVerifier::new("alpha", "zephyr").map_err(|e| format!("{e:?}"))?,
    );
    let mut builder = ApiRouterBuilder::new(MaxRouterModules::try_new(4)?);
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new("/api/project")?,
        || async { (StatusCode::OK, "x".repeat(2_048)) },
    )?;
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new("/api/model")?,
        || async { (StatusCode::BAD_GATEWAY, "x".repeat(2_048)) },
    )?;
    let service = AuthenticatedApiService::new(
        builder.seal(),
        Arc::new(boundary),
        MaxRequestBodyBytes::try_new(64)?,
    );
    Ok(ApiClient::in_process(
        LocalHost::start(service)?,
        BasicCredential::new("alpha", "zephyr")?,
        CliLimits::production(),
    )?)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_past_its_limit_is_refused_and_a_refusal_keeps_its_status() -> TestResult {
    let client = client()?;
    let projects = route::to(Operation::ProjectList, None)?;
    let within = client.exchange(&projects).limit(4_096).send().await?;
    assert_eq!(within.status(), StatusCode::OK);
    assert!(matches!(
        client.exchange(&projects).limit(1_024).send().await,
        Err(ApiClientError::ResponseTooLarge { maximum: 1_024 })
    ));
    let models = route::to(Operation::ModelList, None)?;
    assert!(matches!(
        client.exchange(&models).limit(1_024).send().await,
        Err(ApiClientError::Status(StatusCode::BAD_GATEWAY))
    ));
    Ok(())
}

#[test]
fn an_unreadable_refusal_keeps_its_cli_status_and_cause() {
    let old = ApiClientError::Status(StatusCode::UNAUTHORIZED);
    let err = super::refused(grapt_api::LocalError::RefusalUnread {
        status: 401,
        source: Box::new(grapt_api::LocalError::TimedOut),
    });
    assert_eq!(err.to_string(), old.to_string());
    assert_eq!(err.exit_class(), old.exit_class());
    assert_eq!(
        err.source()
            .and_then(|cause| cause.downcast_ref::<grapt_api::LocalError>()),
        Some(&grapt_api::LocalError::TimedOut)
    );
}
