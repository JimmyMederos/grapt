use super::*;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn policy() -> Policy {
    Policy {
        readable_roots: Vec::new(),
        writable_roots: Vec::new(),
        protected_paths: Vec::new(),
        denied_paths: Vec::new(),
        network: NetworkAccess::Off,
        file_placeholders: Vec::new(),
    }
}

fn expanded(profile: Profile) -> String {
    let mut text = profile.text;
    for (key, value) in profile.parameters {
        text = text.replace(&format!("(param \"{key}\")"), &format!("{value:?}"));
    }
    text
}

#[test]
fn runtime_devices_and_code_mapping_are_scoped_to_the_launcher() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let parent = temp.path().canonicalize()?;
    let node = parent.join("node");
    let snapshot = parent.join("snapshot");
    let writable = parent.join("scratch");
    let denied = writable.join("denied");
    std::fs::write(&node, "image")?;
    std::fs::create_dir(&snapshot)?;
    std::fs::create_dir(&writable)?;
    let policy = Policy {
        readable_roots: vec![node.clone(), snapshot.clone(), denied.join("nested/file")],
        writable_roots: vec![writable.clone()],
        denied_paths: vec![denied.clone()],
        ..policy()
    };
    for executable in [Some(node.as_path()), None] {
        let text = expanded(prepare(&policy, executable)?);
        let devices = text
            .split_once("(allow file-read*")
            .ok_or("missing devices")?
            .1
            .split_once("(vnode-type CHARACTER-DEVICE)")
            .ok_or("untyped devices")?
            .0;
        for name in ["null", "zero", "random", "urandom"] {
            assert!(devices.contains(&format!("(literal \"/dev/{name}\")")));
        }
        assert!(text.contains("(allow dynamic-code-generation)"));
        assert!(text.contains("(deny network*)"));
        for name in ["security.mac.lockdown_mode_state", "kern.bootargs"] {
            assert!(text.contains(&format!("(sysctl-name \"{name}\")")));
        }
        assert!(!text.contains("(sysctl-name-prefix \"hw.optional.\")"));
        assert!(!text.contains("com.apple.system.logger"));
        assert!(text.contains(&format!(
            "(deny file-read* file-map-executable (literal {denied:?}) (subpath {denied:?}))"
        )));
        assert!(!text.contains(&format!("{:?}", denied.join("nested"))));
        for ancestor in parent.ancestors() {
            assert!(text.contains(&format!(
                "(allow file-read-metadata (literal {ancestor:?}))"
            )));
            assert!(!text.contains(&format!("(subpath {ancestor:?})")));
            assert_eq!(
                text.contains(&format!("(allow file-read-data (literal {ancestor:?}))")),
                ancestor == Path::new("/")
            );
        }
        let mappings = text
            .lines()
            .filter(|line| line.starts_with("(allow file-map-executable"))
            .collect::<Vec<_>>();
        let [map] = mappings.as_slice() else {
            return Err("expected a single mapping rule".into());
        };
        if executable.is_some() {
            assert!(map.contains(&format!("(literal {node:?})")));
            assert!(map.contains(&format!(
                "(literal {:?})",
                std::fs::canonicalize("/usr/bin/env")?
            )));
            assert!(map.contains(&format!(
                "(subpath {:?})",
                std::fs::canonicalize("/usr/lib")?
            )));
            assert!(!map.contains(&format!("{snapshot:?}")));
            assert!(!map.contains(&format!("{writable:?}")));
        } else {
            assert!(map.contains(&format!("(subpath {snapshot:?})")));
            assert!(map.contains(&format!("(subpath {writable:?})")));
        }
    }
    Ok(())
}

#[test]
fn ancestor_grants_respect_both_profile_limits() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let mut policy = policy();
    for (count, component, limit) in [(180, 1, "512 path parameters"), (100, 220, "128 KiB")] {
        let name = "a".repeat(component);
        policy.readable_roots = (0..count)
            .map(|i| root.join(format!("{i}{name}/{name}/{name}")))
            .collect();
        let error = prepare(&policy, None)
            .err()
            .ok_or("oversized profile accepted")?;
        assert!(error.to_string().contains(limit), "{error}");
    }
    Ok(())
}
