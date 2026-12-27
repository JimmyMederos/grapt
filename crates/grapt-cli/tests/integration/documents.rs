use std::process::{Output, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const PDF: &[u8] = include_bytes!("../../../grapt-tools/tests/fixtures/pdf/pages.pdf");
const ENCRYPTED: &[u8] = include_bytes!("../../../grapt-tools/tests/fixtures/pdf/locked.pdf");
const NOTEBOOK: &[u8] = include_bytes!("../../../grapt-tools/tests/fixtures/notebook/cells.ipynb");

async fn invoke(args: &[&str], input: &[u8]) -> Result<Output, Box<dyn std::error::Error>> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_grapt-cli"))
        .arg("documents")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    if !input.is_empty() {
        child
            .stdin
            .take()
            .ok_or("missing document input pipe")?
            .write_all(input)
            .await?;
    }
    Ok(tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()).await??)
}

#[tokio::test]
async fn pdf_selection_and_refusal_use_the_cli_pipes() -> Result<(), Box<dyn std::error::Error>> {
    let result = invoke(&["pdf", "1,3"], PDF).await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout)?,
        json!([
            {"number":1,"text":"First (literal) endstream\ncafé"},
            {"number":3,"text":""},
        ])
    );
    let past_end = invoke(&["pdf", "1-4"], PDF).await?;
    assert_eq!(past_end.status.code(), Some(4));
    assert!(past_end.stdout.is_empty());
    assert!(String::from_utf8_lossy(&past_end.stderr).contains("PDF page 4 is outside"));
    let result = invoke(&["pdf", "1"], ENCRYPTED).await?;
    assert_eq!(result.status.code(), Some(4));
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("encrypted PDF"));
    Ok(())
}

#[tokio::test]
async fn notebook_edits_compose_over_cli_pipes() -> Result<(), Box<dyn std::error::Error>> {
    let steps: [&[&str]; 4] = [
        &["edit", "id:intro", "One\nTwo"],
        &["insert", "2", "markdown", "New cell"],
        &["delete", "id:appendix"],
        &["clear-outputs", "index:1"],
    ];
    let mut bytes = NOTEBOOK.to_vec();
    for args in steps {
        let args: Vec<_> = std::iter::once("notebook")
            .chain(args.iter().copied())
            .collect();
        let result = invoke(&args, &bytes).await?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        bytes = result.stdout;
    }
    assert_eq!(bytes.last(), Some(&b'\n'));
    let document: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(document["cells"][0]["source"], json!(["One\n", "Two"]));
    assert_eq!(document["cells"][1]["outputs"], json!([]));
    assert_eq!(document["cells"][1]["execution_count"], Value::Null);
    assert_eq!(document["cells"][2]["source"], json!(["New cell"]));
    let original: Value = serde_json::from_slice(NOTEBOOK)?;
    assert_eq!(document["metadata"], original["metadata"]);

    let read = invoke(&["notebook", "read"], &bytes).await?;
    assert!(
        read.status.success(),
        "{}",
        String::from_utf8_lossy(&read.stderr)
    );
    let cells: Value = serde_json::from_slice(&read.stdout)?;
    assert_eq!(cells[0]["source"], json!("One\nTwo"));
    assert_eq!(cells[2]["index"], json!(2));
    Ok(())
}
