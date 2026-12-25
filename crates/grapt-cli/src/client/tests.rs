//! Runtime witnesses of the shared API client as this CLI drives it: MCP
//! auth over a loopback socket, and a call's own read limit in process.
use std::{error::Error, sync::Arc, time::Duration};

use grapt_api::auth::{AuthenticationPolicyVersion, SubjectId};
use grapt_api::auth_basic::BasicAuthVerifier;
use grapt_api::directory::{MaxPrincipalMappings, SeatDirectoryEntry, SeatPrincipalDirectory};
use grapt_api::router::{ApiRouterBuilder, MaxRouterModules, RouteMethod, RoutePath};
use grapt_api::wire::{McpAuthRequestDto, McpAuthResponseDto, McpAuthState};
use grapt_api::{AuthenticatedApiService, LocalHost, MaxRequestBodyBytes, SeatTrustBoundary};
use grapt_client::api::route;
use grapt_client::contract::{CatalogOperation, Operation};
use grapt_client::http::BasicCredential;
use grapt_types::{ClockAuthority, DeterministicAuthorities, IdAuthority, IdToken, Timestamp};
use http::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{ApiClient, ApiClientError, ClientEndpoint};
use crate::CliLimits;
use crate::ExitClass;

type TestResult = Result<(), Box<dyn Error>>;

async fn exchange(
    server: &str,
    request: McpAuthRequestDto,
    status: u16,
    body: Vec<u8>,
) -> Result<(Result<McpAuthResponseDto, ApiClientError>, String), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint =
        ClientEndpoint::attributed_loopback(&format!("http://{}/", listener.local_addr()?))?;
    let client = ApiClient::loopback_within(
        endpoint,
        Some(("test", "test")),
        CliLimits::production(),
        Duration::from_secs(2),
        Duration::from_secs(2),
    )?;
    let peer = async {
        let (mut stream, _) = listener.accept().await?;
        let mut bytes = Vec::new();
        let end = loop {
            if let Some(position) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                break position + 4;
            }
            if bytes.len() >= 16384 {
                return Err("request headers exceeded fixture bound".into());
            }
            let mut chunk = [0; 1024];
            let count = stream.read(&mut chunk).await?;
            if count == 0 {
                return Err("request ended before headers".into());
            }
            bytes.extend_from_slice(&chunk[..count]);
        };
        let header = std::str::from_utf8(&bytes[..end])?;
        let length: usize = header
            .lines()
            .find_map(|line| {
                line.split_once(':')
                    .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse())
            })
            .ok_or("no content length")??;
        if length > 65536 {
            return Err("request body exceeded fixture bound".into());
        }
        while bytes.len() < end + length {
            let mut chunk = [0; 1024];
            let count = stream.read(&mut chunk).await?;
            if count == 0 {
                return Err("request ended before body".into());
            }
            bytes.extend_from_slice(&chunk[..count]);
        }
        let headers = format!("HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nLocation: http://127.0.0.1:1/credential-leak\r\nConnection: close\r\n\r\n", body.len());
        stream.write_all(headers.as_bytes()).await?;
        stream.write_all(&body).await?;
        Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(bytes)?)
    };
    let operation = client.mcp_auth(server, Some("/repo with space"), &request);
    let (response, captured) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(operation, peer)
    })
    .await?;
    Ok((response, captured?))
}

#[tokio::test]
async fn mcp_auth_uses_existing_credentials_and_escapes_server_and_location() -> TestResult {
    let (response, captured) = exchange(
        "docs/日本",
        McpAuthRequestDto::Logout {},
        200,
        br#"{"login_id":null,"state":"signed_out","authorization_url":null}"#.to_vec(),
    )
    .await?;
    assert_eq!(response?.state, McpAuthState::SignedOut);
    let lower = captured.to_ascii_lowercase();
    assert!(lower.starts_with("post /api/mcp/docs%2f%e6%97%a5%e6%9c%ac/auth?location%5bdirectory%5d=%2frepo+with+space http/1.1"), "{captured}");
    assert!(lower.contains("authorization: basic dgvzddp0zxn0"));
    assert!(captured.ends_with(r#"{"action":"logout"}"#));
    Ok(())
}

#[tokio::test]
async fn mcp_auth_rejects_a_foreign_attempt_redirect_and_oversized_response() -> TestResult {
    let request: McpAuthRequestDto =
        serde_json::from_str(r#"{"action":"status","login_id":"mcl_expected"}"#)?;
    let (result, _) = exchange(
        "docs",
        request,
        200,
        br#"{"login_id":"mcl_other","state":"signed_in","authorization_url":null}"#.to_vec(),
    )
    .await?;
    assert!(matches!(result, Err(ApiClientError::Decode)));
    let (result, _) = exchange("docs", McpAuthRequestDto::Logout {}, 307, Vec::new()).await?;
    assert!(matches!(result, Err(ApiClientError::Status(code)) if code.as_u16() == 307));
    let (result, _) =
        exchange("docs", McpAuthRequestDto::Logout {}, 200, vec![b' '; 65537]).await?;
    assert!(matches!(
        result,
        Err(ApiClientError::ResponseTooLarge { maximum: 65536 })
    ));
    Ok(())
}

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
fn in_process_client() -> Result<ApiClient, Box<dyn Error>> {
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
    let client = in_process_client()?;
    let projects = route::to(Operation::Catalog(CatalogOperation::ProjectList), None)?;
    let within = client.exchange(&projects).limit(4_096).send().await?;
    assert_eq!(within.status(), StatusCode::OK);
    assert!(matches!(
        client.exchange(&projects).limit(1_024).send().await,
        Err(ApiClientError::ResponseTooLarge { maximum: 1_024 })
    ));
    let models = route::to(Operation::Catalog(CatalogOperation::ModelList), None)?;
    assert!(matches!(
        client.exchange(&models).limit(1_024).send().await,
        Err(ApiClientError::Status(StatusCode::BAD_GATEWAY))
    ));
    // A refusal the host could not read ends the command as the same status.
    let unread = ApiClientError::LocalStatus {
        status: StatusCode::UNAUTHORIZED,
        source: grapt_api::LocalError::TimedOut,
    };
    let status = ApiClientError::Status(StatusCode::UNAUTHORIZED);
    assert_eq!(ExitClass::from(&unread), ExitClass::from(&status));
    Ok(())
}

#[tokio::test]
async fn embedded_child_exited_is_idempotent_after_reap() -> TestResult {
    use grapt_client::api::OwnedService;

    let mut command = if cfg!(windows) {
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.args(["/C", "exit", "0"]);
        cmd
    } else {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "exit 0"]);
        cmd
    };
    let embedded = super::EmbeddedChild {
        child: tokio::sync::Mutex::new(Some(command.spawn()?)),
        stderr: std::sync::Mutex::new(None),
        exited: std::sync::OnceLock::new(),
    };
    let first = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = embedded.exited().await {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(first.success());
    assert_eq!(embedded.exited().await, Some(first));
    assert_eq!(embedded.exited().await, Some(first));
    assert!(embedded.child.lock().await.is_none());
    Ok(())
}
