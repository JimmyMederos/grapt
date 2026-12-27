//! `grapt update` admits only a release its trusted key signed, whole and not older.
use super::*;
use crate::installation::{commands, release_signature::Trust};
use ring::signature::{Ed25519KeyPair, KeyPair};

fn signer(seed: u8) -> Result<(Ed25519KeyPair, String)> {
    let pair =
        Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).map_err(|error| error.to_string())?;
    let public = pair.public_key().as_ref().iter();
    let public = public.map(|byte| format!("{byte:02x}")).collect();
    Ok((pair, public))
}

fn sign(package: &Path, pair: &Ed25519KeyPair) -> Result {
    let manifest = std::fs::read(package.join("release-manifest.json"))?;
    std::fs::write(package.join("release-manifest.sig"), pair.sign(&manifest))?;
    Ok(())
}

fn release(root: &Path, identity: &str, version: &str) -> Result<PathBuf> {
    let package = fixture(root, identity)?;
    change_manifest(&package, |manifest| {
        manifest["release_version"] = json!(version);
        manifest["guide_sha256"] = json!(digest(b"synthetic guide"));
    })?;
    sign(&package, &signer(7)?.0)?;
    Ok(package)
}

async fn update(prefix: &Path, package: &Path, trust: &[&str]) -> Result {
    let (prefix, package) = (prefix.to_string_lossy(), package.to_string_lossy());
    let mut arguments = vec!["update", "--from", &package, "--prefix", &prefix];
    arguments.extend(trust);
    let arguments = arguments.into_iter().map(str::to_owned).collect::<Vec<_>>();
    commands::run(&arguments).await?;
    Ok(())
}

fn flip(path: &Path) -> Result {
    let mut bytes = std::fs::read(path)?;
    *bytes.last_mut().ok_or("nothing to flip")? ^= 1;
    Ok(std::fs::write(path, bytes)?)
}

#[tokio::test]
async fn a_signed_release_updates_and_an_older_signed_one_is_not_replayed() -> Result {
    let root = Dir::new("install")?;
    let prefix = prefix(&root.0)?;
    let key = signer(7)?.1;
    let trust = ["--release-key", key.as_str()];
    let old = release(&root.0, A, "0.9.9")?;
    let new = release(&root.0, B, "0.10.0")?;
    let current = || -> Result<_> { Ok(transition::state(&prefix)?.ok_or("no state")?.current) };
    update(&prefix, &old, &trust).await?;
    update(&prefix, &new, &trust).await?;
    assert_eq!(current()?, B);
    let replay = update(&prefix, &old, &trust)
        .await
        .err()
        .ok_or("replayed")?;
    assert!(
        replay
            .to_string()
            .contains("0.9.9 is older than the installed 0.10.0"),
        "{replay}"
    );
    assert_eq!(current()?, B);
    // Builds sharing a version have no order; the installed one may be repeated.
    let twin = release(&root.0, C, "0.10.0")?;
    let refused = update(&prefix, &twin, &trust).await.err().ok_or("twin")?;
    assert!(
        refused
            .to_string()
            .contains("different build from the installed 0.10.0"),
        "{refused}"
    );
    update(&prefix, &new, &trust).await?;
    assert_eq!(current()?, B);
    std::fs::remove_dir_all(&twin)?;
    let dashed = update(&prefix, &new, &["--release-key", "--allow-unsigned"]);
    assert!(dashed
        .await
        .err()
        .ok_or("dashed")?
        .to_string()
        .starts_with("usage:"));
    // A local build stays installable, but only when the user says so.
    let local = fixture(&root.0, C)?;
    let refused = update(&prefix, &local, &[]).await.err().ok_or("no trust")?;
    assert!(
        refused.to_string().contains("no embedded release key"),
        "{refused}"
    );
    update(&prefix, &local, &["--allow-unsigned"]).await?;
    assert_eq!(current()?, C);
    Ok(())
}

#[tokio::test]
async fn every_altered_or_foreign_release_is_refused_before_staging() -> Result {
    for (case, reason) in [
        ("binary", "differs from its digest"),
        ("rehashed", "signature does not match"),
        ("manifest", "signature does not match"),
        ("signature", "signature does not match"),
        ("oversized", "signature does not match"),
        ("missing", "no release-manifest.sig"),
        ("foreign", "signature does not match"),
        ("replayed", "signature does not match"),
        ("target", "platform or build identity"),
        ("guide", "guide differs"),
        ("guideless", "guide differs"),
        ("unparsed", "signature does not match"),
        ("version", "not three dotted numbers"),
    ] {
        let root = Dir::new("install")?;
        let prefix = prefix(&root.0)?;
        let (pair, key) = signer(7)?;
        let trust = ["--release-key", key.as_str()];
        let installed = release(&root.0, A, "1.0.0")?;
        update(&prefix, &installed, &trust).await?;
        let next = release(&root.0, B, "1.0.1")?;
        let signature = next.join("release-manifest.sig");
        match case {
            "binary" => flip(&next.join("grapt"))?,
            "rehashed" => {
                let bridge = next.join("plugin-bridge/index.mjs");
                flip(&bridge)?;
                let hash = digest(&std::fs::read(bridge)?);
                change_manifest(&next, |manifest| {
                    manifest["plugin_runtime"]["assets"]["plugin-bridge/index.mjs"]["sha256"] =
                        json!(hash);
                })?;
            }
            "manifest" => change_manifest(&next, |m| m["release_version"] = json!("1.0.2"))?,
            "signature" => flip(&signature)?,
            "oversized" => {
                std::fs::write(&signature, [std::fs::read(&signature)?, vec![0]].concat())?
            }
            "missing" => std::fs::remove_file(&signature)?,
            "foreign" => sign(&next, &signer(8)?.0)?,
            "replayed" => drop(std::fs::copy(
                installed.join("release-manifest.sig"),
                &signature,
            )?),
            "guide" => flip(&next.join("QUICKSTART.md"))?,
            "guideless" => std::fs::remove_file(next.join("QUICKSTART.md"))?,
            // Judged by signature before it is parsed or a file it names is hashed.
            "unparsed" => {
                std::fs::write(next.join("release-manifest.json"), b"not json")?;
                flip(&next.join("grapt"))?;
            }
            "target" | "version" => {
                let (field, value) = match case {
                    "target" => ("target", "x86_64-pc-windows-msvc"),
                    _ => ("release_version", "1.0"),
                };
                change_manifest(&next, |manifest| manifest[field] = json!(value))?;
                sign(&next, &pair)?;
            }
            other => return Err(format!("unhandled case {other}").into()),
        }
        let refused = update(&prefix, &next, &trust).await.err().ok_or(case)?;
        assert!(refused.to_string().contains(reason), "{case}: {refused}");
        assert_eq!(transition::state(&prefix)?.ok_or("no state")?.current, A);
        assert!(!prefix.join("versions").join(B).exists(), "{case}");
        assert!(!prefix.join("versions/.partial").exists(), "{case}");
    }
    Ok(())
}

#[test]
fn an_embedded_release_key_cannot_be_overridden_or_silently_malformed() -> Result {
    let (pinned, other) = ("ab".repeat(32), "cd".repeat(32));
    let pin = Some(pinned.as_str());
    assert_eq!(Trust::resolve(pin, None, false)?, Trust::Key([0xab; 32]));
    assert_eq!(Trust::resolve(pin, pin, false)?, Trust::Key([0xab; 32]));
    assert_eq!(Trust::resolve(None, pin, false)?, Trust::Key([0xab; 32]));
    assert_eq!(Trust::resolve(None, None, true)?, Trust::Unsigned);
    for (embedded, given, unsigned) in [
        (None, None, false),
        (pin, None, true),
        (pin, Some(other.as_str()), false),
        (Some(""), None, true),
        (Some(&pinned[1..]), None, false),
        (None, Some("+f"), false),
    ] {
        assert!(
            Trust::resolve(embedded, given, unsigned).is_err(),
            "{embedded:?} {given:?}"
        );
    }
    Ok(())
}
