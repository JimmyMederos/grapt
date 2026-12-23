use super::*;
use serde_json::json;

#[tokio::test]
async fn binary_terminal_and_provision_keep_http_exit_classes() -> TestResult {
    for (status, code) in [(404, 3), (403, 4), (503, 12), (0, 12)] {
        for provision in [false, true] {
            let root = Scratch::new("command-failure")?;
            std::fs::write(root.path().join("service.conf"), b"fixture")?;
            let pid = std::process::id();
            let health = json!({"schema":"secode.api.health.v1","pid":pid,"build":"failure-test",
                "environment":"test","service_instance":"instance-live"});
            let (endpoint, peer) = spawn_server(vec![
                Script::json("GET", "/api/health", 200, &health.to_string()),
                Script::status("POST", "/api/session", status),
            ])
            .await?;
            write_discovery_fixture(root.path(), pid, &endpoint, "failure-test")?;
            let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_grapt-cli"));
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if provision {
                command.args(["session", "provision", "--service"]).arg(root.path())
                    .args(["--session", "ses_launch", "--agent", "build", "--model", "vendor/model", "--location"])
                    .arg(root.path()).args(["--identity-entry",
                        r#"{"scope":"project","project_id":"fixture","agent_id":"fixture-agent","mail_transport_protocol":"remote-seat-mail-transport/v2"}"#,
                        "--packet-entry", r#"{"state":"written"}"#]);
            } else {
                command
                    .args(["code", "--profile"])
                    .arg(root.path())
                    .args(["--model", "vendor/model"])
                    .arg(root.path());
            }
            let mut child = command.spawn()?;
            child
                .stdin
                .take()
                .ok_or("stdin absent")?
                .write_all(b"synthetic-capability\n")
                .await?;
            let output =
                tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
                    .await??;
            assert_eq!(output.status.code(), Some(code), "{provision}: {output:?}");
            assert_eq!(peer.await??.len(), 2);
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn embedded_sign_in_io_refusal_keeps_sources_and_exact_stderr() -> TestResult {
    use grapt_login::chatgpt::{SignInError, STATE_FILE};
    use std::error::Error;

    let root = Scratch::new("embedded-sign-in-io")?;
    let profile = root.path().join("profile");
    let product = root.path().join("unused-product");
    std::fs::write(&profile, b"not a directory")?;

    let failure =
        grapt_cli::embedded_client(product.clone(), profile.clone(), CliLimits::production())
            .await
            .err()
            .ok_or("embedded client accepted an unreadable sign-in path")?;
    assert_eq!(failure.exit_class(), ExitClass::Discovery);
    let cause = failure
        .source()
        .and_then(|error| error.downcast_ref::<SignInError>())
        .ok_or("embedded client lost its sign-in cause")?;
    let io = cause
        .source()
        .and_then(|error| error.downcast_ref::<io::Error>())
        .ok_or("sign-in refusal lost its I/O cause")?;
    assert_eq!(io.kind(), io::ErrorKind::NotADirectory);
    let diagnostic = format!("profile sign-in state {STATE_FILE} is unreadable: NotADirectory");
    assert_eq!(failure.to_string(), diagnostic);

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_grapt-cli"))
        .args(["run", "--embedded", "--service"])
        .arg(profile)
        .arg("--product")
        .arg(product)
        .args(["--prompt", "must never reach a model"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    assert_eq!(
        output.status.code(),
        Some(ExitClass::Discovery.code().into())
    );
    assert_eq!(output.stderr, format!("grapt: {diagnostic}\n").as_bytes());
    assert!(output.stdout.is_empty());
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn malformed_release_manifest_keeps_package_and_json_causes() -> TestResult {
    use grapt_cli::installation::{self, PackageError};
    use std::error::Error;

    let root = Scratch::new("package-manifest-json")?;
    std::fs::write(root.path().join("release-manifest.json"), b"!")?;
    let prefix = root.path().join("installation");
    let arguments = [
        "update".to_owned(),
        "--prefix".to_owned(),
        prefix.to_string_lossy().into_owned(),
        "--allow-unsigned".to_owned(),
        "--from".to_owned(),
        root.path().to_string_lossy().into_owned(),
    ];
    let failure = installation::run(&arguments)
        .await
        .err()
        .ok_or("installation accepted a malformed release manifest")?;
    let package = failure
        .source()
        .and_then(|error| error.downcast_ref::<PackageError>())
        .ok_or("installation lost its package cause")?;
    assert!(package
        .source()
        .is_some_and(|error| error.is::<serde_json::Error>()));
    let diagnostic = "release-manifest.json is malformed";
    assert_eq!(failure.to_string(), diagnostic);

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_grapt-cli"))
        .args(arguments)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        output.stderr,
        b"Verifying current installation...\nVerifying package files...\ngrapt: release-manifest.json is malformed\n",
    );
    assert!(output.stdout.is_empty());
    assert!(!prefix.join("current").exists());
    Ok(())
}
