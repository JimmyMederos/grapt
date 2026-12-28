//! An embedding host serves the terminal's service and interface, `serve` and
//! a command's cold start through the CLI's own entry point, with no child
//! process; the standalone host and explicitly named services keep their
//! behaviour.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::test_clock::FixedClock;
use grapt_api::auth::{AuthenticationPolicyVersion, SubjectId};
use grapt_api::auth_basic::BasicAuthVerifier;
use grapt_api::directory::{MaxPrincipalMappings, SeatDirectoryEntry, SeatPrincipalDirectory};
use grapt_api::router::{ApiRouterBuilder, MaxRouterModules, RouteMethod, RoutePath};
use grapt_api::{AuthenticatedApiService, LocalHost, MaxRequestBodyBytes, SeatTrustBoundary};
use grapt_cli::entrypoint::{self, Invocation};
use grapt_cli::{
    ApiClient, CliHost, CliLimits, Finished, Host, HostFailure, HostFuture, HostedTerminal,
    ServiceStart, StartPurpose, TerminalStart,
};
use grapt_client::http::BasicCredential;
use grapt_types::{DeterministicAuthorities, IdAuthority, IdToken};
use http::StatusCode;

type Failure = Box<dyn std::error::Error + Send + Sync>;
type TestResult = Result<(), Failure>;

const PROVIDER_SETUP: &str = r#"{"_tag":"ServiceUnavailableError","service":"provider-setup"}"#;
/// The status the test host's terminal and server answer with.
const HOSTED: u8 = 42;

#[derive(Debug)]
struct FixedIds(IdToken);

impl IdAuthority for FixedIds {
    fn mint(&self) -> IdToken {
        self.0.clone()
    }
}

/// Each terminal the test host started, with its interface's options.
type Terminals = Arc<Mutex<Vec<(TerminalStart, Vec<std::ffi::OsString>)>>>;

/// A host in this process whose service refuses every new Session as a
/// provider not yet set up, and counts the refusals. With a `refusal`, it
/// refuses every service start instead.
struct TestHost {
    terminals: Terminals,
    serves: Mutex<Vec<Vec<String>>>,
    starts: Mutex<Vec<ServiceStart>>,
    service: LocalHost,
    creates: Arc<AtomicUsize>,
    /// The launch mode each Session create stated.
    launches: Arc<Mutex<Vec<String>>>,
    refusal: Option<HostFailure>,
    /// The Sessions created by the time each `finish` ran.
    finishes: Mutex<Vec<usize>>,
}

impl CliHost for TestHost {
    fn terminal<'a>(
        &'a self,
        start: &'a TerminalStart,
    ) -> Option<HostFuture<'a, Result<Box<dyn HostedTerminal>, HostFailure>>> {
        let terminal = TestTerminal {
            start: start.clone(),
            terminals: Arc::clone(&self.terminals),
            service: self.service.clone(),
        };
        Some(Box::pin(async move {
            Ok(Box::new(terminal) as Box<dyn HostedTerminal>)
        }))
    }

    fn serve<'a>(&'a self, arguments: &'a [String]) -> Option<HostFuture<'a, u8>> {
        if let Ok(mut serves) = self.serves.lock() {
            serves.push(arguments.to_vec());
        }
        Some(Box::pin(async { HOSTED }))
    }

    fn finish(&self) -> Option<HostFuture<'_, Finished>> {
        if let Ok(mut finishes) = self.finishes.lock() {
            finishes.push(self.creates.load(Ordering::Acquire));
        }
        Some(Box::pin(async { Finished::new(None, false) }))
    }

    fn start_service<'a>(
        &'a self,
        start: &'a ServiceStart,
    ) -> Option<HostFuture<'a, Result<ApiClient, HostFailure>>> {
        if let Ok(mut starts) = self.starts.lock() {
            starts.push(start.clone());
        }
        if let Some(refusal) = &self.refusal {
            return Some(Box::pin(async move { Err(refusal.clone()) }));
        }
        Some(Box::pin(async move {
            let credential = BasicCredential::new("alpha", "zephyr").map_err(failure)?;
            ApiClient::in_process(self.service.clone(), credential, CliLimits::production())
                .map_err(failure)
        }))
    }
}

/// A terminal that records its start and interface options, reaches the
/// host's service for a selected Session, and runs no interface.
struct TestTerminal {
    start: TerminalStart,
    terminals: Terminals,
    service: LocalHost,
}

impl HostedTerminal for TestTerminal {
    fn client(&self) -> Result<ApiClient, HostFailure> {
        let credential = BasicCredential::new("alpha", "zephyr").map_err(failure)?;
        ApiClient::in_process(self.service.clone(), credential, CliLimits::production())
            .map_err(failure)
    }

    fn run(
        self: Box<Self>,
        arguments: Vec<std::ffi::OsString>,
    ) -> HostFuture<'static, Result<u8, HostFailure>> {
        if let Ok(mut terminals) = self.terminals.lock() {
            terminals.push((self.start.clone(), arguments));
        }
        Box::pin(async { Ok(HOSTED) })
    }
}

fn failure(error: impl std::fmt::Display) -> HostFailure {
    HostFailure {
        class: grapt_cli::ExitClass::Child,
        message: error.to_string(),
    }
}

fn test_host() -> Result<Arc<TestHost>, Failure> {
    test_host_with(None)
}

fn test_host_with(refusal: Option<HostFailure>) -> Result<Arc<TestHost>, Failure> {
    let ids = FixedIds(IdToken::new("host-seam-fixed-id").ok_or("fixture id")?);
    let authorities = DeterministicAuthorities::new(&FixedClock(1_700_000_000_000), &ids);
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
    let creates = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&creates);
    let launches = Arc::new(Mutex::new(Vec::new()));
    let stated = Arc::clone(&launches);
    let mut builder = ApiRouterBuilder::new(MaxRouterModules::try_new(4)?);
    builder.register(
        RouteMethod::Post,
        RoutePath::try_new("/api/session")?,
        move |headers: http::HeaderMap| {
            counted.fetch_add(1, Ordering::AcqRel);
            let launch = headers
                .get("x-grapt-launch")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("absent")
                .to_owned();
            if let Ok(mut stated) = stated.lock() {
                stated.push(launch);
            }
            async { (StatusCode::SERVICE_UNAVAILABLE, PROVIDER_SETUP) }
        },
    )?;
    let service = AuthenticatedApiService::new(
        builder.seal(),
        Arc::new(boundary),
        MaxRequestBodyBytes::try_new(4_096)?,
    );
    Ok(Arc::new(TestHost {
        terminals: Arc::default(),
        serves: Mutex::default(),
        starts: Mutex::default(),
        service: LocalHost::start(service)?,
        creates,
        launches,
        refusal,
        finishes: Mutex::default(),
    }))
}

fn invocation(arguments: &[&str]) -> Invocation {
    Invocation::new("grapt", arguments.iter().copied())
}

/// `run --embedded` on `service`, naming a product binary that does not
/// exist, so only a host can serve it: a child would fail to launch.
fn embedded_run<'a>(service: &'a str, product: &'a str, more: &[&'a str]) -> Invocation {
    let mut arguments = vec![
        "run",
        "--embedded",
        "--service",
        service,
        "--product",
        product,
    ];
    arguments.extend_from_slice(more);
    arguments.push("hello");
    invocation(&arguments)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_serves_the_terminal_and_serve_with_no_child() -> TestResult {
    let host = test_host()?;
    let root = super::Scratch::new("host-seam")?;
    let profile = root.path().join("profile");
    std::fs::create_dir(&profile)?;
    for file in ["service.conf", "basic.credential"] {
        std::fs::write(profile.join(file), b"")?;
    }
    let profile_text = profile.to_str().ok_or("profile path")?;
    let repository = root.path().to_str().ok_or("repository path")?;
    let embedded = Host::embedded(host.clone());
    let hosted = i32::from(HOSTED);
    let code = invocation(&["code", "--profile", profile_text, "--inspect", repository]);
    assert_eq!(entrypoint::run(code, embedded.clone()).await, hosted);
    let serve = invocation(&["serve", "--port", "0"]);
    assert_eq!(entrypoint::run(serve, embedded).await, hosted);
    let terminals = host.terminals.lock().map_err(|_| "terminals")?.clone();
    let [(start, arguments)] = &terminals[..] else {
        return Err(format!("one terminal start expected: {terminals:?}").into());
    };
    assert_eq!(start.profile, profile);
    assert_eq!(start.approval, None);
    // The interface reaches its host in process, so it pins no published
    // product identity; the user's options still reach it.
    let options: Vec<&std::ffi::OsStr> = arguments.iter().map(|value| value.as_os_str()).collect();
    assert_eq!(options[..2], ["--service".as_ref(), profile.as_os_str()]);
    assert!(options.contains(&"--inspect".as_ref()));
    assert!(!options.contains(&"--expect-health".as_ref()));
    let serves = host.serves.lock().map_err(|_| "serves")?.clone();
    assert_eq!(serves, [vec!["--port".to_owned(), "0".to_owned()]]);
    Ok(())
}

/// `grapt code --model` creates the Session the interface then drives: it is
/// interactive, so leaving the interface ends it like any terminal Session.
#[tokio::test(flavor = "multi_thread")]
async fn a_selected_terminal_session_is_created_interactive() -> TestResult {
    let host = test_host()?;
    let root = super::Scratch::new("host-seam-selected")?;
    let profile = root.path().join("profile");
    std::fs::create_dir(&profile)?;
    for file in ["service.conf", "basic.credential"] {
        std::fs::write(profile.join(file), b"")?;
    }
    let profile_text = profile.to_str().ok_or("profile path")?;
    let repository = root.path().to_str().ok_or("repository path")?;
    let code = invocation(&[
        "code",
        "--profile",
        profile_text,
        "--model",
        "vendor/model",
        repository,
    ]);
    // The fixture service refuses the create; only its stated mode matters.
    let _refused = entrypoint::run(code, Host::embedded(host.clone())).await;
    let launches = host.launches.lock().map_err(|_| "launches")?.clone();
    assert_eq!(launches, ["interactive"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_run_is_served_by_the_host_with_no_child() -> TestResult {
    let host = test_host()?;
    let root = super::Scratch::new("host-seam")?;
    let service = root.path().to_str().ok_or("profile path")?;
    // The named product does not exist: only the host can serve this run.
    let product = root.path().join("absent-product");
    let product = product.to_str().ok_or("product path")?;
    let embedded = Host::embedded(host.clone());
    for more in [&[][..], &["--ephemeral"][..]] {
        let code = entrypoint::run(embedded_run(service, product, more), embedded.clone()).await;
        assert_ne!(code, 0, "the stub service refuses every Session");
        assert_ne!(code, i32::from(grapt_cli::ExitClass::Child.code()));
    }
    assert_eq!(host.creates.load(Ordering::Acquire), 2);
    let purposes: Vec<StartPurpose> = host
        .starts
        .lock()
        .map_err(|_| "starts")?
        .iter()
        .map(|start| {
            assert_eq!(start.root, root.path());
            assert_eq!(
                start.product.as_deref(),
                Some(std::path::Path::new(product))
            );
            start.purpose
        })
        .collect();
    assert_eq!(purposes, [StartPurpose::Command, StartPurpose::Ephemeral]);
    // Each run's services were stopped after its command, before the entry
    // point returned and released the installation guard.
    assert_eq!(*host.finishes.lock().map_err(|_| "finishes")?, [1, 2]);
    for more in [
        ["--ephemeral", "--tool-lens", "auto"],
        ["--ephemeral", "--context-compiler", "off"],
    ] {
        let code = entrypoint::run(embedded_run(service, product, &more), embedded.clone()).await;
        assert_eq!(code, i32::from(grapt_cli::ExitClass::Child.code()));
    }
    assert_eq!(host.starts.lock().map_err(|_| "starts")?.len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn named_and_discovered_services_never_reach_the_host() -> TestResult {
    let host = test_host()?;
    let root = super::Scratch::new("host-seam")?;
    let service = root.path().to_str().ok_or("profile path")?;
    let credential = root.path().join("absent.credential");
    let credential = credential.to_str().ok_or("credential path")?;
    let embedded = Host::embedded(host.clone());
    let discovered = invocation(&["run", "--service", service, "hello"]);
    assert_eq!(
        entrypoint::run(discovered, embedded.clone()).await,
        i32::from(grapt_cli::ExitClass::Discovery.code())
    );
    let remote = [
        "run",
        "--remote",
        "https://example.invalid/",
        "--credential",
        credential,
        "hello",
    ];
    let remote = entrypoint::run(invocation(&remote), embedded).await;
    assert_ne!(remote, 0);
    assert!(host.starts.lock().map_err(|_| "starts")?.is_empty());
    assert_eq!(host.creates.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_standalone_host_still_refuses_serve() -> TestResult {
    let code = entrypoint::run(invocation(&["serve"]), Host::standalone()).await;
    assert_ne!(code, 0);
    assert_ne!(code, i32::from(HOSTED));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_refusal_keeps_its_class_and_reason() -> TestResult {
    let refusal = HostFailure {
        class: grapt_cli::ExitClass::Authentication,
        message: "the host refused".to_owned(),
    };
    let host = test_host_with(Some(refusal))?;
    let root = super::Scratch::new("host-seam")?;
    let service = root.path().to_str().ok_or("profile path")?;
    let product = root.path().join("absent-product");
    let product = product.to_str().ok_or("product path")?;
    let code = entrypoint::run(
        embedded_run(service, product, &[]),
        Host::embedded(host.clone()),
    )
    .await;
    assert_eq!(code, i32::from(grapt_cli::ExitClass::Authentication.code()));
    assert_eq!(host.starts.lock().map_err(|_| "starts")?.len(), 1);
    assert_eq!(host.creates.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_commands_offer_existing_and_new_profiles() -> TestResult {
    let host = test_host()?;
    let root = super::Scratch::new("host-seam")?;
    let existing = root.path().to_str().ok_or("profile path")?;
    let created = root.path().join("new-profile");
    let embedded = Host::embedded(host.clone());
    let status = invocation(&["auth", "status", "--profile", existing]);
    entrypoint::run(status, embedded.clone()).await;
    let install = invocation(&[
        "plugin",
        "install",
        "review@local",
        "--service",
        created.to_str().ok_or("new profile path")?,
        "--directory",
        existing,
    ]);
    entrypoint::run(install, embedded).await;
    let starts = host.starts.lock().map_err(|_| "starts")?.clone();
    let offered: Vec<_> = starts
        .iter()
        .map(|start| (start.root.clone(), start.product.clone(), start.purpose))
        .collect();
    assert_eq!(
        offered,
        [
            (
                root.path().to_path_buf(),
                None,
                StartPurpose::Connections { exists: true }
            ),
            (created, None, StartPurpose::Connections { exists: false }),
        ]
    );
    Ok(())
}

/// A background run reaches only a service that outlives it. On a default
/// profile with none running, it is refused before anything starts: no
/// service writes the profile's log.
#[test]
fn a_background_run_on_a_cold_default_profile_starts_nothing() -> TestResult {
    let config = super::Scratch::new("host-seam-config")?;
    let profile = config.path().join("grapt").join("default");
    std::fs::create_dir_all(&profile)?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_grapt-cli"))
        .args(["run", "--background", "hello"])
        .env("HOME", config.path())
        .env("XDG_CONFIG_HOME", config.path())
        .env("APPDATA", config.path())
        .output()?;
    let refused = grapt_cli::RunError::Execution(String::new()).exit_class();
    assert_eq!(output.status.code(), Some(i32::from(refused.code())));
    assert!(String::from_utf8(output.stderr)?.contains("background runs need a persistent service"));
    assert!(
        !profile.join("logs").exists(),
        "a background run started a service"
    );
    Ok(())
}
