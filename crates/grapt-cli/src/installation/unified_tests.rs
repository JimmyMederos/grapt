//! A unified package installs, starts, reverts and prunes beside four-binary
//! ones; its server names exist only as verified copies of `grapt`.
use super::rename_tests::{fixture, TEMPLATE_ID};
use super::{digest, prefix, Dir, Result};
use crate::installation::inventory::Inventory;
use crate::installation::{commands, package, prune, stage, start, transition};
use serde_json::{json, Value};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const ALIASES: [&str; 3] = ["grapt-server", "secode-server", "secode"];
/// Answers the profile check only under the server name, as a unified build
/// serves only under one.
const CLI: &[u8] = b"#!/bin/sh\nif [ \"$1\" = check-profile ]; then [ \"${0##*/}\" = grapt-server ] && [ -d \"$3\" ]; exit $?; fi\nprintf \"%s\\n\" \"$@\"\nexit 7\n";

/// A four-binary fixture reduced to `grapt` and `grapt-migrate`, declaring
/// `aliases`, or the exact unified set.
fn unified(root: &Path, identity: &str, aliases: Option<Value>) -> Result<PathBuf> {
    let source = fixture(root, identity, false)?;
    let read =
        |name| -> Result<Value> { Ok(serde_json::from_slice(&std::fs::read(source.join(name))?)?) };
    let (mut receipt, mut manifest) = (read("build.json")?, read("release-manifest.json")?);
    std::fs::write(source.join("grapt"), CLI)?;
    let cli = json!({"bytes": CLI.len(), "sha256": digest(CLI)});
    receipt["outputs"] =
        json!({"grapt": cli, "grapt-migrate": receipt["outputs"]["grapt-migrate"]});
    receipt["commands"][0]["produces"] = json!(["grapt", "grapt-migrate"]);
    let receipt = serde_json::to_vec(&receipt)?;
    for dropped in ["grapt-server", "grapt-tui"] {
        std::fs::remove_file(source.join(dropped))?;
        for section in ["binaries", "signing"] {
            manifest[section]
                .as_object_mut()
                .ok_or("fixture section missing")?
                .remove(dropped);
        }
    }
    manifest["binaries"]["grapt"]["sha256"] = cli["sha256"].clone();
    manifest["binaries"]["grapt"]["bytes"] = cli["bytes"].clone();
    for entry in manifest["binaries"]
        .as_object_mut()
        .ok_or("binaries missing")?
        .values_mut()
    {
        entry["build_receipt_sha256"] = json!(digest(&receipt));
    }
    manifest["entry_points"] = json!(["grapt", "grapt-migrate"]);
    let aliases = aliases.unwrap_or_else(
        || json!({"grapt-server":"grapt", "secode-server":"grapt", "secode":"grapt"}),
    );
    manifest["compat_aliases_removal"] = if aliases.is_null() {
        Value::Null
    } else {
        json!("Remove after server-name consumers migrate.")
    };
    manifest["compat_aliases"] = aliases;
    std::fs::write(source.join("build.json"), receipt)?;
    std::fs::write(
        source.join("release-manifest.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    Ok(source)
}

async fn run(arguments: &[&str]) -> Result {
    commands::run(
        &arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect::<Vec<_>>(),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn unified_aliases_are_verified_copies_of_grapt_and_a_tampered_one_refuses() -> Result {
    for aliases in [
        Value::Null,
        json!({"secode":"grapt", "secode-server":"grapt-server"}),
        json!({"grapt-server":"grapt", "secode-server":"grapt"}),
        json!({"grapt-server":"grapt-migrate", "secode-server":"grapt", "secode":"grapt"}),
    ] {
        let root = Dir::new("install")?;
        assert!(
            package::Package::verify(&unified(&root.0, TEMPLATE_ID, Some(aliases.clone()))?)
                .is_err(),
            "{aliases}"
        );
    }
    let root = Dir::new("install")?;
    let prefix = prefix(&root.0)?;
    let source = unified(&root.0, TEMPLATE_ID, None)?;
    run(&[
        "update",
        "--allow-unsigned",
        "--from",
        &source.to_string_lossy(),
        "--prefix",
        &prefix.to_string_lossy(),
    ])
    .await?;
    let bin = prefix.join("versions").join(TEMPLATE_ID).join("bin");
    for alias in ALIASES {
        assert_eq!(std::fs::read(bin.join(alias))?, CLI, "{alias}");
        let metadata = std::fs::metadata(bin.join(alias))?;
        assert_eq!(metadata.nlink(), 1);
        assert_eq!(metadata.mode() & 0o7777, 0o700);
    }
    let installed = transition::verified_current(&prefix)?.ok_or("active package disappeared")?;
    std::fs::write(bin.join("secode-server"), b"#!/bin/sh\nexit 0\n")?;
    assert_eq!(std::fs::read(bin.join("grapt"))?, CLI);
    assert!(
        stage::materialize(&installed).is_err(),
        "a tampered alias was accepted"
    );
    Ok(())
}

#[test]
fn alias_rejects_changed_targets_before_publish_and_retries_cleanly() -> Result {
    let root = Dir::new("install")?;
    let bin = unified(&root.0, TEMPLATE_ID, None)?;
    let package = package::Package::verify(&bin)?;
    let mut changed = CLI.to_vec();
    changed[0] ^= 1;
    for bytes in [changed, CLI[1..].to_vec(), [CLI, b"x"].concat()] {
        std::fs::write(bin.join("grapt"), bytes)?;
        assert!(stage::materialize(&package).is_err());
        for alias in ALIASES {
            assert!(!bin.join(alias).try_exists()?);
        }
    }
    std::fs::write(bin.join("grapt"), CLI)?;
    stage::materialize(&package)?;
    for alias in ALIASES {
        assert_eq!(std::fs::read(bin.join(alias))?, CLI);
    }
    Ok(())
}

#[test]
fn a_unified_alias_starts_the_active_build_under_its_own_name() -> Result {
    let root = Dir::new("install")?;
    let bin = root.0.join("versions/a/bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::write(bin.join("grapt-server"), CLI)?;
    assert_eq!(
        start::redirect(Inventory::Unified, &bin, &bin.join("grapt-server")),
        None
    );
    let retained = root.0.join("versions/b/bin");
    assert_eq!(
        start::redirect(Inventory::Unified, &bin, &retained.join("grapt-server")),
        Some(bin.join("grapt-server"))
    );
    // An alias the active version lacks starts its CLI, as before.
    assert_eq!(
        start::redirect(Inventory::Unified, &bin, &retained.join("secode")),
        Some(bin.join("grapt"))
    );
    // After a revert, a retained unified server alias starts the active server.
    for (inventory, server) in [
        (Inventory::Current, "grapt-server"),
        (Inventory::Legacy, "secode-server"),
    ] {
        assert_eq!(
            start::redirect(inventory, &bin, &retained.join(server)),
            Some(bin.join(server))
        );
    }
    Ok(())
}

#[tokio::test]
async fn reverting_to_unified_rematerializes_and_checks_the_profile_as_its_server() -> Result {
    let root = Dir::new("install")?;
    let prefix = prefix(&root.0)?;
    let newer = "2222222222222222222222222222222222222222";
    for source in [
        unified(&root.0, TEMPLATE_ID, None)?,
        fixture(&root.0, newer, false)?,
    ] {
        run(&[
            "update",
            "--allow-unsigned",
            "--from",
            &source.to_string_lossy(),
            "--prefix",
            &prefix.to_string_lossy(),
        ])
        .await?;
    }
    let server = prefix
        .join("versions")
        .join(TEMPLATE_ID)
        .join("bin/grapt-server");
    std::fs::remove_file(&server)?;
    let profile = root.0.join("profile");
    std::fs::create_dir(&profile)?;
    run(&[
        "revert",
        "--prefix",
        &prefix.to_string_lossy(),
        "--profile",
        &profile.to_string_lossy(),
    ])
    .await?;
    assert_eq!(
        transition::state(&prefix)?.ok_or("state missing")?.current,
        TEMPLATE_ID
    );
    assert_eq!(std::fs::read(server)?, CLI);
    Ok(())
}

#[test]
fn prune_retires_unified_and_four_binary_versions_with_their_aliases() -> Result {
    let root = Dir::new("install")?;
    let prefix = prefix(&root.0)?;
    for index in 1..=6 {
        let identity = format!("{index:040x}");
        let source = if index % 2 == 1 {
            unified(&root.0, &identity, None)?
        } else {
            fixture(&root.0, &identity, false)?
        };
        stage::materialize(&stage::install(
            &prefix,
            &package::Package::verify(&source)?,
        )?)?;
        transition::activate(&prefix, &identity)?;
    }
    prune::run(&prefix)?;
    for index in 1..=6 {
        assert_eq!(
            prefix
                .join("versions")
                .join(format!("{index:040x}"))
                .exists(),
            index >= 3
        );
    }
    assert!(transition::verified_current(&prefix)?.is_some());
    Ok(())
}
