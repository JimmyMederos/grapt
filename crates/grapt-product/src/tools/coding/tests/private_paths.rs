//! A walk authorized for a home directory never enters its credential stores.
use super::*;

#[test]
fn walks_step_around_credential_stores_unless_the_store_is_the_scope() -> Result<(), String> {
    let scratch = Scratch::new("private-paths")?;
    let root = &scratch.0;
    let io = |error: std::io::Error| error.to_string();
    std::fs::create_dir_all(root.join("home/.ssh")).map_err(io)?;
    std::fs::write(root.join("home/.ssh/id_rsa"), "fixture-key").map_err(io)?;
    std::fs::write(root.join("home/.npmrc"), "fixture-key").map_err(io)?;
    std::fs::write(root.join("home/notes.txt"), "fixture-key").map_err(io)?;
    let calls = |path: &Path| {
        [
            (
                GREP_TOOL,
                serde_json::json!({"path":path,"pattern":"fixture","include_ignored":true}),
            ),
            (
                GLOB_TOOL,
                serde_json::json!({"path":path,"pattern":"**","include_ignored":true}),
            ),
            (
                LIST_TOOL,
                serde_json::json!({"path":path,"include_ignored":true}),
            ),
        ]
    };
    let nested = root.join("workspace");
    std::fs::create_dir(&nested).map_err(io)?;
    for (tool, value) in calls(&root.join("home")) {
        // Once below the workspace, once as an absolute path outside it.
        let inside = call(root, tool, value.clone())?;
        let prepared = prepare(&nested, tool, &input(value.clone())?)?;
        let EffectTarget::Coding(target) = prepared.target else {
            return Err("wrong prepared effect".into());
        };
        let outside = run(&nested, &private(root)?, &target, &input(value)?)?;
        let outside = String::from_utf8(outside).map_err(|error| error.to_string())?;
        for output in [inside.to_string(), outside] {
            assert!(output.contains("notes.txt"), "{tool}: {output}");
            assert!(!output.contains("id_rsa"), "{tool}: {output}");
            assert_eq!(output.matches("private-path").count(), 2, "{output}");
            assert!(output.matches("fixture-key").count() < 2, "{output}");
        }
    }
    for (tool, value) in calls(&root.join("home/.ssh")) {
        let output = call(root, tool, value)?.to_string();
        assert!(output.contains("id_rsa"), "{tool}: {output}");
    }
    Ok(())
}
