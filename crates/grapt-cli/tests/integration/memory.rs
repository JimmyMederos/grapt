use std::fs;
use std::process::{Output, Stdio};
use std::time::Duration;

use crate::tmp_guard::Dir;
use grapt_service::memory::{MemoryName, MemoryStore};
use serde_json::Value;
use tokio::process::Command;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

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

#[tokio::test]
async fn memory_cli_lists_shows_searches_and_clears_per_workspace() -> TestResult {
    let tmp = Dir::new("mem-cli")?;
    let service = tmp.join("service");
    let ws_a = tmp.join("ws-a");
    let ws_b = tmp.join("ws-b");
    fs::create_dir_all(&service)?;
    fs::create_dir_all(&ws_a)?;
    fs::create_dir_all(&ws_b)?;

    let service_str = service.to_str().ok_or("service utf8")?;
    let ws_a_str = ws_a.to_str().ok_or("ws_a utf8")?;
    let ws_b_str = ws_b.to_str().ok_or("ws_b utf8")?;

    let empty = invoke_json(service_str, ws_a_str, &["list"]).await?;
    assert_eq!(empty["service_root"], service_str);
    assert_eq!(empty["files"].as_array().map(Vec::len), Some(0));

    let store_a = MemoryStore::open(&service, &ws_a)?;
    store_a.write(&MemoryName::parse("MEMORY")?, "# Index\nPrefer nextest.\n")?;
    store_a.write(&MemoryName::parse("arch")?, "Keep notes outside git.\n")?;

    let listed = invoke_json(service_str, ws_a_str, &["list"]).await?;
    assert_eq!(listed["service_root"], service_str);
    let files = listed["files"].as_array().ok_or("files array")?;
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["name"], "MEMORY");
    assert_eq!(files[1]["name"], "arch");

    let shown = invoke_json(service_str, ws_a_str, &["show", "arch"]).await?;
    assert_eq!(shown["service_root"], service_str);
    assert_eq!(shown["content"], "Keep notes outside git.\n");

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
    assert_eq!(found["service_root"], service_str);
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

#[tokio::test]
async fn memory_cli_resolves_repo_local_profile_when_service_omitted() -> TestResult {
    let tmp = Dir::new("mem-cli")?;
    let repo = tmp.join("repo");
    let repo_profile = repo.join(".grapt");
    fs::create_dir_all(&repo_profile)?;

    let store = MemoryStore::open(&repo_profile, &repo)?;
    store.write(&MemoryName::parse("MEMORY")?, "Repo profile memory.\n")?;

    let repo_str = repo.to_str().ok_or("repo utf8")?;
    let output = invoke(&["list", "--project", repo_str, "--json"]).await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(body["service_root"], repo_profile.display().to_string());
    let files = body["files"].as_array().ok_or("files array")?;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], "MEMORY");
    Ok(())
}
