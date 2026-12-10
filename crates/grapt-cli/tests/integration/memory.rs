use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use grapt_types::memory::workspace_canonical_key;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::process::Command;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> TestResult<Self> {
        let base = std::env::temp_dir();
        for attempt in 0..1000_u32 {
            let root = base.join(format!("grapt-memory-cli-{}-{attempt}", std::process::id()));
            match fs::create_dir(&root) {
                Ok(()) => return Ok(Self(root)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err("could not create scratch dir".into())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn invoke(args: &[&str]) -> TestResult<Output> {
    let child = Command::new(env!("CARGO_BIN_EXE_grapt-cli"))
        .arg("memory")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    Ok(tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()).await??)
}

async fn invoke_json(service: &str, project: &str, sub: &[&str]) -> TestResult<Value> {
    let mut args = sub.to_vec();
    args.extend(["--service", service, "--project", project, "--json"]);
    let output = invoke(&args).await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn bucket_dir(service: &Path, workspace: &Path) -> TestResult<std::path::PathBuf> {
    let canonical = fs::canonicalize(workspace)?;
    let key = workspace_canonical_key(canonical.to_str().ok_or("non-utf8 workspace")?);
    let digest: [u8; 32] = Sha256::digest(key.as_bytes()).into();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(service.join("memory").join(hex))
}

#[tokio::test]
async fn memory_cli_lists_shows_searches_and_clears_per_workspace() -> TestResult {
    let tmp = Scratch::new()?;
    let service = tmp.path().join("service");
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    fs::create_dir_all(&service)?;
    fs::create_dir_all(&ws_a)?;
    fs::create_dir_all(&ws_b)?;

    let service_str = service.to_str().ok_or("service utf8")?;
    let ws_a_str = ws_a.to_str().ok_or("ws_a utf8")?;
    let ws_b_str = ws_b.to_str().ok_or("ws_b utf8")?;

    let empty = invoke_json(service_str, ws_a_str, &["list"]).await?;
    assert_eq!(empty["files"].as_array().map(Vec::len), Some(0));

    let bucket = bucket_dir(&service, &ws_a)?;
    fs::create_dir_all(&bucket)?;
    fs::write(
        bucket.join("MEMORY.md"),
        "# Index
Prefer nextest.
",
    )?;
    fs::write(
        bucket.join("arch.md"),
        "Keep notes outside git.
",
    )?;

    let listed = invoke_json(service_str, ws_a_str, &["list"]).await?;
    let files = listed["files"].as_array().ok_or("files array")?;
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["name"], "MEMORY");
    assert_eq!(files[1]["name"], "arch");

    let shown = invoke_json(service_str, ws_a_str, &["show", "arch"]).await?;
    assert_eq!(
        shown["content"],
        "Keep notes outside git.
"
    );

    let missing = invoke(&[
        "show",
        "absent",
        "--service",
        service_str,
        "--project",
        ws_a_str,
    ])
    .await?;
    assert_eq!(missing.status.code(), Some(3));

    let found = invoke_json(service_str, ws_a_str, &["search", "OUTSIDE GIT"]).await?;
    let hits = found["hits"].as_array().ok_or("hits array")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["name"], "arch");

    let isolated = invoke_json(service_str, ws_b_str, &["search", "OUTSIDE GIT"]).await?;
    assert_eq!(isolated["hits"].as_array().map(Vec::len), Some(0));

    let cleared_one = invoke_json(service_str, ws_a_str, &["clear", "arch"]).await?;
    assert_eq!(cleared_one["deleted"], true);

    let cleared_all = invoke_json(service_str, ws_a_str, &["clear", "--all"]).await?;
    assert_eq!(cleared_all["cleared"], 1);

    let after = invoke_json(service_str, ws_a_str, &["list"]).await?;
    assert_eq!(after["files"].as_array().map(Vec::len), Some(0));
    Ok(())
}
