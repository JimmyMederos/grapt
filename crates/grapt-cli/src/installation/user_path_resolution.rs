//! Read-only System Path resolution, run inside the bounded registry worker.
use crate::installation::{error::UserPathError, InstallationError};
use std::path::Path;

fn expanded(
    value: &str,
    resolve: &mut impl FnMut(&str) -> Result<Option<String>, InstallationError>,
) -> Result<String, InstallationError> {
    let mut output = String::new();
    let mut rest = value;
    for _ in 0..64 {
        let Some((literal, tail)) = rest.split_once('%') else {
            output.push_str(rest);
            return if output.len() <= super::CAP {
                Ok(output)
            } else {
                Err(UserPathError::ExpandedSystemDirectoryExceedsBound.into())
            };
        };
        output.push_str(literal);
        let Some((name, tail)) = tail.split_once('%') else {
            return Err(UserPathError::SystemContainsUnresolvedPercentReference.into());
        };
        output.push_str(
            &resolve(name)?.ok_or(UserPathError::SystemContainsUnknownEnvironmentVariable)?,
        );
        if output.len() > super::CAP {
            return Err(UserPathError::ExpandedSystemDirectoryExceedsBound.into());
        }
        rest = tail;
    }
    Err(UserPathError::SystemExpansionExceedsReferenceBound.into())
}

fn process_extensions() -> Result<Option<String>, InstallationError> {
    // Extensions are applied by the user's shell after environment merging.
    std::env::var_os("PATHEXT")
        .map(|value| {
            value
                .into_string()
                .map_err(|_| InstallationError::UserPath(UserPathError::PathExtValidUnicode))
        })
        .transpose()
}

pub(super) fn verify(
    system: &str,
    expand: bool,
    entry: &str,
    bundled: bool,
) -> Result<(), InstallationError> {
    #[cfg(not(test))]
    let mut resolve = super::system_value;
    #[cfg(test)]
    let mut resolve = |_: &str| Ok(None);
    verify_with(
        system,
        expand,
        entry,
        bundled,
        &mut resolve,
        process_extensions()?,
    )
}

fn verify_with(
    system: &str,
    expand: bool,
    entry: &str,
    bundled: bool,
    resolve: &mut impl FnMut(&str) -> Result<Option<String>, InstallationError>,
    pathext: Option<String>,
) -> Result<(), InstallationError> {
    let system = if expand {
        expanded(system, resolve)?
    } else {
        system.into()
    };
    let mut extensions = vec![
        "exe".to_owned(),
        "com".into(),
        "cmd".into(),
        "bat".into(),
        "ps1".into(),
    ];
    if let Some(value) = pathext {
        if value.len() > 1024 {
            return Err(UserPathError::PathExtExceedsCommandResolutionBound.into());
        }
        for (index, value) in value.split(';').enumerate() {
            if index >= 32 {
                return Err(UserPathError::PathExtExceedsExtensions.into());
            }
            if value.is_empty() {
                continue;
            }
            let value = value
                .strip_prefix('.')
                .filter(|value| {
                    !value.is_empty()
                        && value.len() <= 16
                        && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
                .ok_or(UserPathError::PathExtContainsUnsupportedCommandExtension)?
                .to_ascii_lowercase();
            if !extensions.contains(&value) {
                extensions.push(value);
            }
        }
    }
    let commands: &[&str] = if bundled {
        &["grapt", "se"]
    } else {
        &["grapt"]
    };
    for (index, directory) in system.split(';').enumerate() {
        if index >= 512 {
            return Err(UserPathError::SystemExceedsDirectories.into());
        }
        if directory.trim().is_empty() {
            continue;
        }
        let directory = directory.trim().trim_matches('"');
        if !Path::new(directory).is_absolute() {
            return Err(UserPathError::SystemContainsRelativeDirectoryThat.into());
        }
        if super::normalize(directory) == super::normalize(entry) {
            return Ok(());
        }
        for name in commands {
            for extension in &extensions {
                match std::fs::symlink_metadata(
                    Path::new(directory).join(format!("{name}.{extension}")),
                ) {
                    Ok(_) => {
                        return Err(UserPathError::SystemShadowsBeforeInstallationS(
                            name.to_string(),
                        )
                        .into())
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(UserPathError::SystemCommandResolutionUnreadable(error).into())
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn native_machine_shadow_refuses_a_first_user_entry() -> Result<(), String> {
        let root = Scratch(std::env::temp_dir().join(format!(
            "grapt-system-path-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        let system = root.0.join("system");
        let owned = root.0.join("owned");
        for directory in [&system, &owned] {
            std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        }
        let entry = owned.to_str().ok_or("fixture path is not Unicode")?;
        let current = super::super::Snapshot {
            kind: Some(false),
            bytes: Vec::new(),
        }
        .with_text(entry)?;
        assert!(super::super::plan_install(&current, entry, None)?.is_none());
        let machine = system.to_str().ok_or("fixture path is not Unicode")?;
        for command in ["se.exe", "grapt.exe", "se.cmd"] {
            let conflict = system.join(command);
            std::fs::write(&conflict, b"synthetic command; never execute")
                .map_err(|error| error.to_string())?;
            assert!(
                verify(machine, false, entry, true)
                    .is_err_and(|reason| reason.to_string().contains("System Path shadows")),
                "a first USER entry was accepted behind a shadowing System command"
            );
            assert!(verify_with(
                "%DIRECTORIES%",
                true,
                entry,
                true,
                &mut |name| { Ok((name == "DIRECTORIES").then(|| format!("{machine};{entry}"))) },
                None
            )
            .is_err_and(|reason| reason.to_string().contains("System Path shadows")));
            let machine_tools = machine.to_owned();
            let user_tools = entry.to_owned();
            let mut system_environment = |name: &str| {
                Ok(name
                    .eq_ignore_ascii_case("TOOLS")
                    .then(|| machine_tools.clone()))
            };
            let mut merged_environment = |name: &str| {
                Ok(name
                    .eq_ignore_ascii_case("TOOLS")
                    .then(|| user_tools.clone()))
            };
            assert!(
                verify_with("%TOOLS%", true, entry, true, &mut system_environment, None)
                    .is_err_and(|reason| reason.to_string().contains("System Path shadows")),
                "USER TOOLS override hid the System command"
            );
            assert!(
                verify_with("%TOOLS%", true, entry, true, &mut merged_environment, None).is_ok()
            );
            assert!(verify(&format!("{entry};{machine}"), false, entry, true).is_ok());
            std::fs::remove_file(conflict).map_err(|error| error.to_string())?;
        }
        let custom = system.join("se.fixture");
        std::fs::write(&custom, b"synthetic association; never execute")
            .map_err(|error| error.to_string())?;
        assert!(verify_with(
            machine,
            false,
            entry,
            true,
            &mut |_| Ok(None),
            Some(".FIXTURE".into())
        )
        .is_err_and(|reason| reason.to_string().contains("System Path shadows")));
        std::fs::remove_file(custom).map_err(|error| error.to_string())?;
        verify(machine, false, entry, true)?;
        Ok(())
    }
    #[test]
    fn system_expansion_is_bounded_and_unknown_or_relative_paths_refuse() -> Result<(), String> {
        assert_eq!(
            expanded("%ROOT%/bin", &mut |name| Ok(
                (name == "ROOT").then(|| "/system".into())
            ))?,
            "/system/bin"
        );
        assert!(expanded("%UNKNOWN%/bin", &mut |_| Ok(None)).is_err());
        assert!(expanded(&"%ROOT%".repeat(65), &mut |_| Ok(Some(String::new()))).is_err());
        assert!(verify("relative-directory", false, "/owned", true).is_err());
        assert!(verify(&";".repeat(512), false, "/owned", true)
            .is_err_and(|reason| reason.to_string().contains("512 directories")));
        assert!(verify_with(
            "",
            false,
            "/owned",
            true,
            &mut |_| Ok(None),
            Some("not-an-extension".into())
        )
        .is_err_and(|reason| reason.to_string().contains("PATHEXT")));
        Ok(())
    }
}
