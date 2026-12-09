use super::*;
use crate::dogfood::tools::diagnostics::document;
use serde_json::json;
use std::error::Error;

const SERVER: &str = include_str!("../../../../../tests/fixtures/lsp_daemon.py");

fn fixture(root: &Path) -> Result<config::Entry, Box<dyn Error>> {
    let script = root.join("server.py");
    std::fs::write(&script, SERVER)?;
    Ok(config::Entry {
        command: vec![
            if cfg!(windows) { "python" } else { "python3" }.to_owned(),
            script
                .to_str()
                .ok_or("fixture path is not UTF-8")?
                .to_owned(),
        ],
        environment: [
            ("LSP_STARTS", "starts"),
            ("LSP_OPENS", "opens"),
            ("LSP_EXIT_MARKER", "exits"),
        ]
        .into_iter()
        .map(|(name, file)| (name.into(), root.join(file).to_string_lossy().into_owned()))
        .collect(),
        ..Default::default()
    })
}

fn diagnostic(
    root: &Path,
    entry: &config::Entry,
    text: &[u8],
) -> Result<protocol::Operation, Box<dyn Error>> {
    let relative = Path::new("unit.lsp");
    std::fs::write(root.join(relative), text)?;
    Ok(protocol::Operation::Diagnostics(vec![document(
        root, relative, text, entry,
    )?]))
}

async fn call(
    pool: &Pool,
    launch: &Launch,
    operation: protocol::Operation,
) -> Result<Value, ProcessError> {
    let (_source, cancellation) = ToolCancellation::channel();
    pool.request(
        launch.clone(),
        operation,
        Instant::now() + Duration::from_secs(8),
        &cancellation,
    )
    .await
}

#[tokio::test]
async fn warm_stdio_latency_idle_reap_and_drop() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = &temp.path().canonicalize()?;
    let entry = fixture(root)?;
    let launch = Launch::resolve(root, root, &[], &entry)?;
    let pool = Pool {
        idle: Duration::from_millis(400),
        ..Pool::default()
    };
    let first = call(&pool, &launch, diagnostic(root, &entry, b"initial")?).await?;
    assert_eq!(first[0]["items"][0]["message"], "initial");

    let start = Instant::now();
    let latest = call(&pool, &launch, diagnostic(root, &entry, b"updated")?).await?;
    let elapsed = start.elapsed();
    eprintln!("warm diagnostics: {elapsed:?}");
    assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
    assert_eq!(latest[0]["items"][0]["message"], "updated");

    for method in ["definition", "references", "hover", "documentSymbol"] {
        let query = protocol::Operation::Navigation {
            document: document(root, Path::new("unit.lsp"), b"updated", &entry)?,
            method: match method {
                "definition" => "textDocument/definition",
                "references" => "textDocument/references",
                "hover" => "textDocument/hover",
                _ => "textDocument/documentSymbol",
            },
            position: (method != "documentSymbol").then_some((0, 0)),
        };
        let start = Instant::now();
        assert!(!call(&pool, &launch, query).await?.is_null());
        let elapsed = start.elapsed();
        eprintln!("warm {method}: {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(100),
            "{method}: {elapsed:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root.join("starts"))?
            .lines()
            .count(),
        1
    );

    let mut idle_worker = pool.worker(launch.clone())?;
    let _settled = tokio::time::timeout(Duration::from_secs(6), idle_worker.outcome()).await?;
    assert_eq!(
        std::fs::read_to_string(root.join("exits"))?.lines().count(),
        1
    );
    assert_absent(root, 0)?;
    let after = call(&pool, &launch, diagnostic(root, &entry, b"ignore-exit")?).await?;
    assert_eq!(after[0]["items"][0]["message"], "ignore-exit");
    let mut completion = pool.worker(launch)?.finished;
    drop(pool);
    if completion.borrow().is_none() {
        tokio::time::timeout(Duration::from_secs(6), completion.changed()).await??;
    }
    assert!(completion.borrow().is_some());
    assert_eq!(
        std::fs::read_to_string(root.join("exits"))?.lines().count(),
        2
    );
    assert_absent(root, 1)?;
    Ok(())
}

fn assert_absent(root: &Path, row: usize) -> Result<(), Box<dyn Error>> {
    let started = std::fs::read_to_string(root.join("starts"))?;
    let event: Value = serde_json::from_str(started.lines().nth(row).ok_or("missing spawn")?)?;
    let pid = event["pid"].as_u64().ok_or("missing PID")?;
    #[cfg(target_os = "linux")]
    assert!(
        !Path::new("/proc").join(pid.to_string()).exists(),
        "daemon {pid} was not reaped"
    );
    #[cfg(not(target_os = "linux"))]
    let _pid = pid;
    Ok(())
}

#[tokio::test]
async fn rust_analyzer_document_symbols_when_installed() -> Result<(), Box<dyn Error>> {
    let probe = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new("rust-analyzer")
            .arg("--version")
            .kill_on_drop(true)
            .output(),
    )
    .await?;
    match probe {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("rust-analyzer executable unavailable");
            return Ok(());
        }
        Ok(status)
            if !status.status.success()
                && String::from_utf8_lossy(&status.stderr).contains("not installed") =>
        {
            eprintln!("rust-analyzer component unavailable");
            return Ok(());
        }
        Ok(status) => assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        ),
        Err(error) => return Err(error.into()),
    }

    let temp = tempfile::tempdir()?;
    let root = &temp.path().canonicalize()?;
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    std::fs::create_dir(root.join("src"))?;
    let path = Path::new("src/lib.rs");
    let text = b"pub fn visible_symbol() {}\n";
    std::fs::write(root.join(path), text)?;
    let entry = config::Entry {
        command: vec!["rust-analyzer".to_owned()],
        initialization: json!({"checkOnSave":false,"cargo":{"buildScripts":{"enable":false}},"procMacro":{"enable":false}}),
        ..Default::default()
    };
    let launch = Launch::resolve(root, root, &[], &entry)?;
    let pool = Pool::default();
    let symbols = call(
        &pool,
        &launch,
        protocol::Operation::Navigation {
            document: document(root, path, text, &entry)?,
            method: "textDocument/documentSymbol",
            position: None,
        },
    )
    .await?;
    assert!(symbols.to_string().contains("visible_symbol"), "{symbols}");
    pool.shutdown().await?;
    Ok(())
}
