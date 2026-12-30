//! Workspace creation plans and parent refusals.
use super::*;
use serde_json::json;

#[test]
fn missing_read_reports_parent_and_write_creates_it_after_preflight(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = scratch_dir("missing-file")?;
    let root = &scratch.0;
    let args = json!({"path":"DIAGNOSIS.md"});
    let read = call(root, READ_LINES_TOOL, args)
        .err()
        .ok_or("missing file was read")?;
    assert!(
        read.contains("DIAGNOSIS.md not found; nearest existing parent: .")
            && !read.contains("use write"),
        "{read}"
    );
    let value = json!({"path":"a/b/c/file.txt","content":"x"});
    prepare(root, WRITE_TOOL, &input(value.clone())?)?;
    assert!(!root.join("a").exists());
    assert_eq!(call(root, WRITE_TOOL, value)?["created"], true);
    assert_eq!(std::fs::read(root.join("a/b/c/file.txt"))?, b"x");
    Ok(())
}

#[test]
fn invalid_parents_are_refused_before_creation() -> Result<(), Box<dyn std::error::Error>> {
    let scratch = scratch_dir("parent-refusal")?;
    let root = &scratch.0;
    let external = tempfile::tempdir()?;
    std::fs::write(root.join("file"), "existing")?;
    for path in [
        "bad/../escape",
        ".git/new/file",
        "bad/.grapt/file",
        "file/new/file",
        &"bad/".repeat(66),
        external.path().join("bad/file").to_str().ok_or("utf8")?,
    ] {
        let args = json!({"path":path,"content":"x"});
        assert!(call(root, WRITE_TOOL, args).is_err(), "{path}");
    }
    assert!(!root.join("bad").exists());
    assert!(!root.join(".git").exists());
    assert!(!external.path().join("bad").exists());
    #[cfg(unix)]
    {
        let args = input(json!({"path":"link/new/file","content":"x"}))?;
        let EffectTarget::Coding(target) = prepare(root, WRITE_TOOL, &args)?.target else {
            return Err("write target".into());
        };
        std::os::unix::fs::symlink(external.path(), root.join("link"))?;
        assert!(prepare(root, WRITE_TOOL, &args).is_err());
        assert!(run(root, &private(root)?, &target, &args).is_err());
        assert!(!external.path().join("new").exists());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_unreadable_write_parent_keeps_its_cause_unlike_a_missing_one() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let scratch = scratch_dir("unreadable-parent")?;
    let root = &scratch.0;
    let docs = root.join("docs");
    std::fs::create_dir_all(docs.join("hidden")).map_err(|error| error.to_string())?;
    call(
        root,
        WRITE_TOOL,
        json!({"path":"docs/absent/NOTE.md","content":"x"}),
    )?;
    assert!(docs.join("absent/NOTE.md").is_file());
    std::fs::set_permissions(&docs, std::fs::Permissions::from_mode(0o000))
        .map_err(|error| error.to_string())?;
    // The counterexample needs a real PermissionDenied (a privileged runner
    // reads through mode 000), so its absence fails rather than passes, and
    // is checked before the write it would otherwise let through.
    let probe = std::fs::symlink_metadata(docs.join("hidden")).map(|_| ());
    let denied = match &probe {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Some(call(
            root,
            WRITE_TOOL,
            json!({"path":"docs/hidden/NOTE.md","content":"x"}),
        )),
        _ => None,
    };
    std::fs::set_permissions(&docs, std::fs::Permissions::from_mode(0o755))
        .map_err(|error| error.to_string())?;
    let denied = denied
        .ok_or_else(|| {
            format!(
                "precondition unavailable: mode 000 parent was not PermissionDenied ({probe:?})"
            )
        })?
        .err()
        .ok_or("a file was written under an unreadable directory")?;
    assert!(
        denied.contains("docs/hidden is unreadable") && !denied.contains("does not exist"),
        "{denied}"
    );
    assert!(!docs.join("hidden/NOTE.md").exists(), "write leaked");
    Ok(())
}

#[test]
fn patch_preflight_and_partial_write_errors() -> Result<(), Box<dyn std::error::Error>> {
    let scratch = scratch_dir("parent-errors")?;
    let root = &scratch.0;
    let op = json!({"op":"create","path":"missing/file","content":"x"});
    let ops = json!({"operations":[op]});
    let error = call(root, PATCH_TOOL, ops).err().ok_or("patch applied")?;
    assert!(
        error.contains("parent directory") && error.contains("does not exist"),
        "{error}"
    );
    assert!(!root.join("missing").exists());
    let args = input(json!({"path":"shared/first/second/file","content":"x"}))?;
    let EffectTarget::Coding(target) = prepare(root, WRITE_TOOL, &args)?.target else {
        return Err("write target".into());
    };
    std::fs::create_dir(root.join("shared"))?;
    let file = file_effects::prepare_write(root, &target, &args)?;
    patch::CREATE_WRITE_FAULT.with(|fault| fault.set(true));
    let failure = file.run_bytes(root).err().ok_or("write applied")?;
    let detail = failure.to_string();
    assert!(detail.contains("injected create write failure"), "{detail}");
    let patch::PatchError::CreatedParents { paths, .. } = failure else {
        return Err("missing directory report".into());
    };
    let first = PathBuf::from("shared/first");
    assert_eq!(paths, [first.clone(), first.join("second")]);
    Ok(())
}
