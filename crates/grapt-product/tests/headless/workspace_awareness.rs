//! Workspace facts and chronological file guidance at the provider boundary.
use super::*;
use serde_json::{json, Value};

pub(super) fn while_held(
    config: &Path,
    workspace: &Path,
) -> Outcome<(grapt_sandbox::TargetEntry, String)> {
    let git = grapt_sandbox::Bwrap::target_entry(&workspace.join(".git"))?;
    let ambient =
        grapt_extensions::instructions::ambient_observation(config, workspace, workspace)?;
    Ok((git, ambient.workspace(workspace, true)))
}

fn run(
    layout: &process_fixture::SiblingWorkspace,
    lens: &str,
    mut calls: Vec<Script>,
) -> Outcome<Vec<String>> {
    let settings = layout.service.join("service.conf");
    fs::write(
        &settings,
        fs::read_to_string(&settings)? + "permission_preset=bypass\n",
    )?;
    calls.push(Script::Success);
    let count = calls.len();
    let provider = ProviderFixture::start(calls);
    let mut child = layout.spawn_controlled_with(provider.address, &[("GRAPT_TOOL_LENS", lens)]);
    let address = await_ready(&layout.service, &mut child);
    let session = create_in(address, &layout.workspace);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"check workspace"}"#,
    );
    wait_calls(&provider.calls, count);
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&layout.service);
    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), count);
    for pair in bodies.windows(2) {
        prompt_cache::assert_extends(&pair[0], &pair[1], lens);
    }
    Ok(bodies)
}

#[test]
fn empty_workspace_explains_real_bwrap_placeholders_only_when_enabled() -> Outcome<()> {
    let _journey = process_journey_custody();
    let base = root("workspace-awareness");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    for enabled in [true, false] {
        let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
        let config = layout.service.join("global-config");
        fs::create_dir_all(&config)?;
        fs::write(
            config.join("grapt.json"),
            json!({"sandbox":{"enabled":enabled}}).to_string(),
        )?;
        let mut calls = Vec::new();
        if enabled {
            calls.push(exec(
                "call_protected",
                r#"
                for name in AGENTS.md AGENTS.override.md CLAUDE.md; do
                    test -d "$name" && test ! -f "$name" || exit 1
                    (printf x > "$name") 2>/dev/null && exit 2
                    (printf x > "$name/child") 2>/dev/null && exit 3
                    rmdir "$name" 2>/dev/null && exit 4
                    printf x > replacement || exit 5
                    mv -Tf replacement "$name" 2>/dev/null && exit 6
                    rm replacement || exit 7
                    mkdir replacement || exit 8
                    mv -T replacement "$name" 2>/dev/null && exit 9
                    rmdir replacement || exit 10
                    echo "blocked $name"
                done"#,
            ));
        }
        assert!(fs::read_dir(&layout.workspace)?.next().is_none());
        let bodies = run(&layout, "openai-shell", calls)?;
        let request: Value = serde_json::from_str(&bodies[0])?;
        let system = request["input"]
            .as_array()
            .ok_or("missing input")?
            .iter()
            .filter(|item| item["role"] == "developer")
            .map(Value::to_string)
            .collect::<String>();
        assert!(
            system.contains("Git repository: no") && system.contains("Root instructions: none"),
            "{system}"
        );
        assert_eq!(system.contains("Sandbox: Linux (bwrap)"), enabled);
        assert!(
            bodies[0].contains(r#""name":"exec_command""#)
                && !bodies[0].contains(r#""name":"read""#)
        );
        if enabled {
            let result = output(&bodies, 1, "call_protected")?;
            for name in ["AGENTS.md", "AGENTS.override.md", "CLAUDE.md"] {
                assert!(result.contains(&format!("blocked {name}")), "{result}");
            }
        }
        assert!(fs::read_dir(&layout.workspace)?.next().is_none());
    }
    Ok(())
}

#[test]
fn scoped_mutations_extend_the_request_and_deduplicate_patch_sources() -> Outcome<()> {
    let _journey = process_journey_custody();
    let base = root("workspace-mutations");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let sub = layout.workspace.join("sub");
    fs::create_dir_all(sub.join("deep"))?;
    fs::write(sub.join("AGENTS.md"), "nested-guidance")?;
    fs::write(sub.join("deep/AGENTS.md"), "deeper-guidance")?;
    fs::write(
        sub.join("note.ipynb"),
        include_bytes!("../../../grapt-tools/tests/fixtures/notebook/cells.ipynb"),
    )?;
    fs::write(sub.join("a"), "old\n")?;
    let input = |tool, arguments| Script::ToolInput {
        call: tool,
        tool,
        arguments,
    };
    let bodies = run(
        &layout,
        "canonical",
        vec![
            input(
                "apply_patch",
                json!({"input":"*** Begin Patch\n*** Add File: sub/deep/b\n+second\n*** Update File: sub/a\n@@\n-old\n+new\n*** End Patch"}),
            ),
            input("write", json!({"path":"sub/c","content":"original"})),
            input(
                "edit",
                json!({"path":"sub/c","old_text":"original","new_text":"edited"}),
            ),
            input(
                "patch",
                json!({"operations":[{"op":"create","path":"sub/d","content":"d"},{"op":"create","path":"sub/e","content":"e"}]}),
            ),
            input(
                "edit_notebook",
                json!({"path":"sub/note.ipynb","operation":"replace","cell_id":"cell-0","source":"updated"}),
            ),
        ],
    )?;
    assert!(!bodies[0].contains("nested-guidance"));
    for (index, tool) in ["apply_patch", "write", "edit", "patch", "edit_notebook"]
        .iter()
        .enumerate()
    {
        let request: Value = serde_json::from_str(&bodies[index + 1])?;
        let raw = request["input"]
            .as_array()
            .ok_or("missing input")?
            .iter()
            .find(|item| {
                item["call_id"] == *tool
                    && matches!(
                        item["type"].as_str(),
                        Some("function_call_output" | "custom_tool_call_output")
                    )
            })
            .and_then(|item| item["output"].as_str())
            .ok_or_else(|| format!("missing {tool} output at step {index}"))?;
        let receipt: Value =
            serde_json::from_str(raw).map_err(|e| format!("{tool}: {e}: {raw}"))?;
        assert_eq!(raw.matches("nested-guidance").count(), 1, "{raw}");
        let rows = &receipt["scopedInstructions"];
        assert_eq!(rows[0]["path"], "sub/AGENTS.md");
        if *tool == "apply_patch" {
            assert_eq!(rows[0]["appliesTo"], json!(["sub/a", "sub/deep/b"]));
            assert_eq!(rows[1]["content"], "deeper-guidance");
        }
    }
    assert_eq!(fs::read_to_string(sub.join("a"))?, "new\n");
    assert_eq!(fs::read_to_string(sub.join("c"))?, "edited");
    Ok(())
}
