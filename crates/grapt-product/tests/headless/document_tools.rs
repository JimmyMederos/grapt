//! Workspace PDF pages and notebook cells reach the model through real tools.
use super::*;
use serde_json::json;

const PDF: &[u8] = include_bytes!("../../../grapt-tools/tests/fixtures/pdf/pages.pdf");
const NOTEBOOK: &[u8] = include_bytes!("../../../grapt-tools/tests/fixtures/notebook/cells.ipynb");

#[test]
fn a_model_reads_pdf_pages_and_edits_one_notebook_cell() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("document-tools");
    prepare(&root, 200_000);
    let workspace = super::root("document-tools-workspace");
    process_fixture::cleanup(&workspace);
    fs::create_dir_all(&workspace)?;
    fs::write(workspace.join("paper.pdf"), PDF)?;
    fs::write(workspace.join("cells.ipynb"), NOTEBOOK)?;
    let edit = json!({"path":"cells.ipynb","operation":"replace","cell_id":"cell-0","source":"print('edited')"});
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_read_pdf",
            tool: "read_pdf",
            arguments: json!({"path":"paper.pdf","pages":"2"}),
        },
        Script::ToolInput {
            call: "call_edit_notebook",
            tool: "edit_notebook",
            arguments: edit,
        },
        Script::Success,
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let _approver = approval::Attachment::open(address, "*");
    let created = json(
        address,
        "POST",
        "/api/session",
        &json!({"location":{"directory":workspace}}).to_string(),
    );
    let session = created["data"]["id"]
        .as_str()
        .ok_or("Session has no identity")?;
    let prompt = json!({"text":"read the paper, then fix the notebook"}).to_string();
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        &prompt,
    );
    permission_residuals::wait_session_idle(address, session);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    let bodies = locked(&provider.bodies).clone();
    let read = bodies
        .get(1)
        .ok_or("the read_pdf result never reached the model")?;
    assert!(
        read.contains("--- page 2 ---") && read.contains("Second page"),
        "{read}"
    );
    let notebook: serde_json::Value =
        serde_json::from_slice(&fs::read(workspace.join("cells.ipynb"))?)?;
    assert_eq!(notebook["cells"][1]["source"], "print('edited')");
    assert_eq!(
        notebook["cells"][1]["outputs"][0]["output_type"],
        "display_data"
    );
    assert_eq!(
        notebook["cells"][0]["metadata"]["extension"]["tags"][0],
        "keep"
    );
    child.stop_after_witness(&root);
    process_fixture::cleanup(&workspace);
    process_fixture::cleanup(&root);
    Ok(())
}
