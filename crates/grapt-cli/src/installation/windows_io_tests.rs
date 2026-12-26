//! Native Windows adapter tests; Linux execution supplies no Windows credit.

use std::path::PathBuf;

use super::{directory, read, regular, replace, sync_directory, write_new};
use crate::tmp_guard::Dir;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[test]
fn directory_flush_requires_an_actual_successful_native_flush() -> Result {
    let root = Dir::new("windows-io")?;
    sync_directory(&root.0)?;
    Ok(())
}

#[test]
fn regular_input_retains_identity_and_refuses_delete_until_drop() -> Result {
    let root = Dir::new("windows-io")?;
    let path = root.0.join("input");
    write_new(&path, b"verified input")?;
    let held = regular(&path)?;
    assert!(std::fs::remove_file(&path).is_err());
    assert!(std::fs::rename(&path, root.0.join("moved")).is_err());
    assert_eq!(read(&path, 14)?, b"verified input");
    assert!(read(&path, 13).is_err());
    drop(held);
    std::fs::remove_file(path)?;
    Ok(())
}

#[test]
fn a_held_record_refuses_replace_and_preserves_both_bytes() -> Result {
    let root = Dir::new("windows-io")?;
    let current = root.0.join("current");
    write_new(&current, b"old")?;
    let held = regular(&current)?;
    assert!(replace(&current, b"new").is_err());
    assert_eq!(read(&current, 3)?, b"old");
    assert_eq!(read(&root.0.join("current.new"), 3)?, b"new");
    drop(held);
    replace(&current, b"new")?;
    assert_eq!(read(&current, 3)?, b"new");
    assert!(!root.0.join("current.new").exists());
    Ok(())
}

#[test]
fn nonregular_and_unbounded_routes_never_become_installer_inputs() -> Result {
    let root = Dir::new("windows-io")?;
    assert!(regular(&root.0).is_err());
    assert!(directory(&PathBuf::from("relative")).is_err());
    assert!(directory(&root.0.join("..")).is_err());
    assert!(directory(&PathBuf::from(r"\\server\share\installation")).is_err());
    assert!(write_new(&root.0.join("absent/input"), b"x").is_err());
    Ok(())
}
