//! Outside-workspace absolute paths: reads work freely while writes route
//! through `external_directory` and protected control metadata stays blocked.

use super::*;

#[test]
fn outside_workspace_reads_succeed_and_writes_keep_protected_metadata_blocked() -> Result<(), String>
{
    let scratch = Scratch::new("outside-workspace")?;
    let root = &scratch.0;
    let outside = Scratch::new("outside-workspace-target")?;
    let readable = outside.0.join("hello.txt");
    std::fs::write(&readable, b"hello outside\n").map_err(|error| error.to_string())?;

    // Explicit absolute list/glob/grep outside workspace succeed.
    let listed = call(root, LIST_TOOL, serde_json::json!({"path": outside.0}))?;
    assert!(listed["entries"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["path"] == "hello.txt")));

    let found = call(
        root,
        GREP_TOOL,
        serde_json::json!({"path": outside.0, "pattern": "hello outside"}),
    )?;
    assert_eq!(found["matches"][0]["path"], "hello.txt");

    // Writing a normal file outside workspace prepares cleanly (permission_plan adds
    // `external_directory`), while `.grapt` and `AGENTS.md` remain hard-blocked.
    let target = outside.0.join("note.txt");
    let prepared = prepare(
        root,
        WRITE_TOOL,
        &input(serde_json::json!({"path": target.to_string_lossy(), "content": "ok"}))?,
    )?;
    assert_eq!(prepared.action, "fs.create");
    assert!(crate::tools::paths::is_outside_workspace(root, &target));

    let protected_agents = outside.0.join("AGENTS.md");
    assert!(prepare(
        root,
        WRITE_TOOL,
        &input(serde_json::json!({"path": protected_agents.to_string_lossy(), "content": "bad"}))?,
    )
    .is_err());

    let grapt_dir = outside.0.join(".grapt");
    std::fs::create_dir_all(&grapt_dir).map_err(|error| error.to_string())?;
    let secret = grapt_dir.join("secrets.json");
    std::fs::write(&secret, b"{}").map_err(|error| error.to_string())?;
    assert!(call(root, LIST_TOOL, serde_json::json!({"path": grapt_dir})).is_err());
    assert!(prepare(
        root,
        WRITE_TOOL,
        &input(serde_json::json!({"path": secret.to_string_lossy(), "content": "bad"}))?,
    )
    .is_err());
    Ok(())
}
